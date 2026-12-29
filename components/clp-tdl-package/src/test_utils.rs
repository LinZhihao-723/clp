//! Stand-ins for the results cache and for the libraries that aggregations use, for tests.

use std::collections::HashMap;
use std::io::Read;
use std::io::Write;
use std::net::TcpListener;
use std::net::TcpStream;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;

use clp_rust_utils::clp_config::package::config::ResultsCache;
use clp_rust_utils::job_config::QueryJobId;
use mongodb::bson::Document;
use mongodb::bson::doc;

/// Builds a stand-in for the library that aggregates archives with Velox in `directory`.
///
/// # Returns
///
/// The path of the library on success.
///
/// # Errors
///
/// ## Forwarded from calls
///
/// * [`build_stub`]'s errors.
pub fn build_velox_stub(directory: &Path, name: &str, flags: &[&str]) -> anyhow::Result<PathBuf> {
    build_stub(directory, name, flags, "clp-velox", "velox_stub.c")
}

/// Builds a stand-in for the library that reads the columns of archives in `directory`.
///
/// # Returns
///
/// The path of the library on success.
///
/// # Errors
///
/// ## Forwarded from calls
///
/// * [`build_stub`]'s errors.
pub fn build_columns_stub(directory: &Path, name: &str, flags: &[&str]) -> anyhow::Result<PathBuf> {
    build_stub(directory, name, flags, "clp-columns", "columns_stub.c")
}

/// Starts a stand-in for a results cache that holds hits with the given timestamps for each query
/// job. It can only answer queries for a search's progress, of which it evaluates only the
/// collection and the limit.
///
/// # Returns
///
/// The connection settings of the stand-in on success.
///
/// # Errors
///
/// ## Forwarded from calls
///
/// * [`TcpListener::bind`]'s errors.
/// * [`TcpListener::local_addr`]'s errors.
pub fn start_results_cache_stand_in(
    hit_timestamps_millisecs: HashMap<QueryJobId, Vec<i64>>,
) -> anyhow::Result<ResultsCache> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    let hit_timestamps_millisecs = Arc::new(hit_timestamps_millisecs);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.expect("the stand-in accepts connections");
            let hit_timestamps_millisecs = Arc::clone(&hit_timestamps_millisecs);
            std::thread::spawn(move || {
                while answer_command(&mut stream, &hit_timestamps_millisecs).is_ok() {}
            });
        }
    });
    Ok(ResultsCache {
        host: "127.0.0.1".to_owned(),
        port,
        ..ResultsCache::default()
    })
}

/// Reads a command in MongoDB's `OP_MSG` format from the stream and answers it.
///
/// # Errors
///
/// ## Forwarded from calls
///
/// * [`Read::read_exact`]'s errors.
/// * [`usize::try_from`]'s errors.
/// * [`Document::from_reader`]'s errors.
/// * [`aggregate_hits`]'s errors.
/// * [`Document::to_writer`]'s errors.
/// * [`i32::try_from`]'s errors.
/// * [`Write::write_all`]'s errors.
///
/// # Panics
///
/// Panics if the message is too short to have a section.
fn answer_command(
    stream: &mut TcpStream,
    hit_timestamps_millisecs: &HashMap<QueryJobId, Vec<i64>>,
) -> anyhow::Result<()> {
    const OP_MSG: i32 = 2013;
    const NUM_HEADER_FIELDS: usize = 5;

    let mut header = [[0; size_of::<i32>()]; NUM_HEADER_FIELDS];
    stream.read_exact(header.as_flattened_mut())?;
    let [message_len, request_id, ..] = header.map(i32::from_le_bytes);
    let mut section = vec![0; usize::try_from(message_len)? - size_of_val(&header)];
    stream.read_exact(&mut section)?;
    let (_kind, command) = section
        .split_first()
        .expect("a section starts with its kind");
    let command = Document::from_reader(command)?;
    let reply = if let Ok(collection) = command.get_str("aggregate") {
        let progress = aggregate_hits(collection, &command, hit_timestamps_millisecs)?;
        doc! {
            "ok": 1,
            "cursor": {
                "id": 0_i64,
                "ns": format!("clp-query-results.{collection}"),
                "firstBatch": Vec::from_iter(progress),
            },
        }
    } else {
        doc! {
            "ok": 1,
            "isWritablePrimary": true,
            "minWireVersion": 0,
            "maxWireVersion": 27,
            "maxBsonObjectSize": 16 * 1024 * 1024,
            "maxMessageSizeBytes": 48_000_000,
            "maxWriteBatchSize": 100_000,
        }
    };

    let mut section = vec![0];
    reply.to_writer(&mut section)?;
    let message_len = i32::try_from(size_of_val(&header) + section.len())?;
    let header = [message_len, 0, request_id, OP_MSG, 0].map(i32::to_le_bytes);
    stream.write_all(header.as_flattened())?;
    stream.write_all(&section)?;
    Ok(())
}

/// # Returns
///
/// The number of the newest hits that an `aggregate` command's limit keeps and the timestamp of the
/// last one on success, or [`None`] if the collection has no hits.
///
/// # Errors
///
/// ## Returned directly
///
/// * [`anyhow::Error`] if the command's pipeline has no limit.
///
/// ## Forwarded from calls
///
/// * [`str::parse`]'s errors.
/// * [`Document::get_array`]'s errors.
/// * [`usize::try_from`]'s errors.
/// * [`i32::try_from`]'s errors.
fn aggregate_hits(
    collection: &str,
    command: &Document,
    hit_timestamps_millisecs: &HashMap<QueryJobId, Vec<i64>>,
) -> anyhow::Result<Option<Document>> {
    let pipeline = command.get_array("pipeline")?;
    let Some(limit) = pipeline
        .iter()
        .find_map(|stage| stage.as_document()?.get_i64("$limit").ok())
    else {
        anyhow::bail!("the pipeline must have a limit");
    };

    let mut timestamps_millisecs = hit_timestamps_millisecs
        .get(&collection.parse()?)
        .cloned()
        .unwrap_or_default();
    timestamps_millisecs.sort_unstable_by(|left, right| right.cmp(left));
    timestamps_millisecs.truncate(usize::try_from(limit)?);
    let count = i32::try_from(timestamps_millisecs.len())?;
    Ok(timestamps_millisecs.last().map(|&nth_timestamp_millisecs| {
        doc! {
            "_id": null,
            "count": count,
            "nth_timestamp_millisecs": nth_timestamp_millisecs,
        }
    }))
}

/// Builds a stand-in for the library of `component` in `directory`.
///
/// # Returns
///
/// The path of the library on success.
///
/// # Errors
///
/// ## Returned directly
///
/// * [`anyhow::Error`] if the compiler fails.
///
/// ## Forwarded from calls
///
/// * [`Command::status`]'s errors.
fn build_stub(
    directory: &Path,
    name: &str,
    flags: &[&str],
    component: &str,
    source: &str,
) -> anyhow::Result<PathBuf> {
    let package = Path::new(env!("CARGO_MANIFEST_DIR"));
    let path = directory.join(format!("lib{name}.so"));
    let status = Command::new("cc")
        .args([
            "-std=gnu11",
            "-Wall",
            "-Wextra",
            "-Werror",
            "-shared",
            "-fPIC",
        ])
        .args(flags)
        .arg("-I")
        .arg(package.join("..").join(component).join("include"))
        .arg("-o")
        .arg(&path)
        .arg(package.join("tests").join(source))
        .status()?;
    anyhow::ensure!(status.success(), "failed to compile the stand-in: {status}");
    Ok(path)
}
