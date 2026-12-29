//! The library that reads the columns of archives: loading it, and calling its C interface, which
//! `components/clp-columns/include/clp_columns/clp_columns.h` defines.

use std::collections::HashMap;
use std::mem::offset_of;
use std::num::NonZeroUsize;
use std::path::Path;
use std::path::PathBuf;
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::OnceLock;
use std::sync::PoisonError;

use arrow_array::ArrayRef;
use arrow_array::ffi::FFI_ArrowArray;
use arrow_array::ffi::from_ffi_and_data_type;
use arrow_array::make_array;
use arrow_schema::DataType;
use clp_aggregation_engine::BoundAggregate;
use clp_aggregation_engine::ColumnType;
use clp_aggregation_engine::Comparison;
use clp_aggregation_engine::Condition;
use clp_aggregation_engine::Engine;
use clp_aggregation_engine::EngineError;
use clp_aggregation_engine::EngineStats;
use clp_aggregation_engine::GroupOutput;
use clp_aggregation_engine::RawInstant;
use clp_aggregation_engine::ReadError;
use clp_aggregation_engine::ReadErrorKind;
use clp_aggregation_engine::ReaderStats;
use clp_aggregation_engine::SharedTableReader;
use clp_aggregation_engine::TableBatch;
use clp_aggregation_engine::TableReader;
use clp_rust_utils::job_config::SearchQuery;
use clp_rust_utils::task_io::query::aggregation::AggregateColumn;
use clp_rust_utils::task_io::query::aggregation::AggregateFunction;
use clp_rust_utils::task_io::query::grouping::GroupMap;
use clp_rust_utils::task_io::query::grouping::GroupMaps;
use clp_rust_utils::task_io::query::grouping::GroupQuery;
use clp_rust_utils::task_io::query::grouping::MapValue;
use libloading::os::unix::Library;
use libloading::os::unix::RTLD_LOCAL;
use libloading::os::unix::RTLD_NOW;

use crate::aggregator_map::AggregatorMap;
use crate::aggregator_map::AggregatorMapError;
use crate::aggregator_map::append_key_part;
use crate::aggregator_map::check_total;
use crate::common::clp_home;
use crate::velox::ArchiveAggregates;
use crate::velox::ArchiveRequest;
use crate::velox::ArchiveStats;
use crate::velox::CallError;
use crate::velox::RawColumn;
use crate::velox::RawError;
use crate::velox::RawInitOptions;
use crate::velox::RawString;
use crate::velox::Status;
use crate::velox::call;
use crate::velox::raw_len;

/// An error loading the library.
#[derive(Debug, thiserror::Error)]
pub enum LoadError {
    #[error(
        "this worker was built without the library for columns: `{path}` not found",
        path = path.display()
    )]
    NotFound { path: PathBuf },

    #[error("the library for columns needs a CPU with `{feature}`")]
    #[cfg_attr(
        not(target_arch = "x86_64"),
        expect(dead_code, reason = "for x86-64 CPUs")
    )]
    MissingCpuFeature { feature: &'static str },

    #[error("failed to load the library for columns: {0}")]
    Open(libloading::Error),

    #[error(
        "the library for columns has version {actual} of the interface instead of {ABI_VERSION}"
    )]
    AbiVersion { actual: u32 },

    #[error("failed to initialize the library for columns: {0}")]
    Init(CallError),
}

/// An error aggregating an archive.
#[derive(Debug, thiserror::Error)]
pub enum AggregateError {
    #[error(transparent)]
    Engine(#[from] EngineError),

    #[error("the engine returned {actual} values for {expected} aggregates")]
    NumValues { expected: usize, actual: usize },

    #[error("the engine returned an invalid value: {0}")]
    InvalidValue(#[from] clp_rust_utils::task_io::query::aggregation::Error),

    #[error("the engine returned invalid groups")]
    InvalidGroups,

    #[error(transparent)]
    Map(#[from] AggregatorMapError),
}

impl From<ReadError> for AggregateError {
    fn from(error: ReadError) -> Self {
        Self::Engine(EngineError::Read(error))
    }
}

/// An archive whose rows to group.
///
/// # Type Parameters
///
/// * `'request` - The lifetime of the borrowed location, ID and query.
pub struct GroupRequest<'request> {
    /// The path of the archive's file or directory.
    pub location: &'request str,

    /// The ID that the library's messages name.
    pub archive_id: &'request str,

    pub query: &'request GroupQuery,
}

/// The groups of one archive.
#[derive(Debug)]
pub struct ArchiveGroups {
    /// The maps of [`GroupQuery::maps`].
    pub maps: Vec<AggregatorMap>,

    pub num_groups: usize,

    /// Looking up the texts of the keys.
    pub text_nanos: u64,

    /// Creating the maps from the groups and the texts.
    pub map_nanos: u64,

    pub stats: ArchiveStats,
}

/// The loaded and initialized library. It stays loaded until the process ends.
#[derive(Debug)]
pub struct ColumnsLibrary {
    open: OpenFunction,
    next_batch: NextBatchFunction,
    get_key_texts: GetKeyTextsFunction,
    get_stats: GetStatsFunction,
    close: CloseFunction,
    max_free_memory: u64,
}

impl ColumnsLibrary {
    /// Factory function.
    ///
    /// Loads the library at `path` and initializes it, with `max_free_memory` as the limit for the
    /// free memory in bytes that the process keeps, or 0 to leave the allocator unchanged.
    ///
    /// # Returns
    ///
    /// The library on success.
    ///
    /// # Errors
    ///
    /// ## Returned directly
    ///
    /// * [`LoadError::NotFound`] if there is no file at `path`.
    /// * [`LoadError::AbiVersion`] if the library implements another version of the interface.
    ///
    /// ## Forwarded from calls
    ///
    /// * [`check_cpu`]'s errors.
    /// * [`resolve`]'s errors.
    /// * [`Library::open`]'s errors, as [`LoadError::Open`].
    /// * [`call`]'s errors, as [`LoadError::Init`].
    ///
    /// # Safety
    ///
    /// The file at `path` must be a library that implements `clp_columns.h` in the version that its
    /// `clp_columns_abi_version` returns, or that lacks some of the functions.
    pub unsafe fn load(path: &Path, max_free_memory: u64) -> Result<Self, LoadError> {
        if !path.exists() {
            return Err(LoadError::NotFound {
                path: path.to_owned(),
            });
        }
        check_cpu()?;

        // SAFETY: the caller guarantees what the library is, and the CPU can run its initializers.
        let library =
            unsafe { Library::open(Some(path), RTLD_NOW | RTLD_LOCAL).map_err(LoadError::Open) }?;
        // Arrays can call the library at any time.
        let library: &'static Library = Box::leak(Box::new(library));

        // SAFETY: the function has this type in every version of the interface.
        let abi_version: AbiVersionFunction =
            unsafe { resolve(library, c"clp_columns_abi_version") }?;
        // SAFETY: the function can be called at any time.
        let actual = unsafe { abi_version() };
        if ABI_VERSION != actual {
            return Err(LoadError::AbiVersion { actual });
        }

        // SAFETY: the functions have these types in this version of the interface.
        let (build_info, init, open, next_batch, get_key_texts, get_stats, close) = unsafe {
            (
                resolve::<BuildInfoFunction>(library, c"clp_columns_build_info")?,
                resolve::<InitFunction>(library, c"clp_columns_init")?,
                resolve::<OpenFunction>(library, c"clp_columns_open")?,
                resolve::<NextBatchFunction>(library, c"clp_columns_next_batch")?,
                resolve::<GetKeyTextsFunction>(library, c"clp_columns_get_key_texts")?,
                resolve::<GetStatsFunction>(library, c"clp_columns_get_stats")?,
                resolve::<CloseFunction>(library, c"clp_columns_close")?,
            )
        };

        let options = RawInitOptions {
            log_level: LOG_LEVEL_WARNING,
            reserved: 0,
            max_free_memory,
        };
        call(|error| -> i32 {
            // SAFETY: both pointers are valid during the call.
            unsafe { init(&raw const options, error) }
        })
        .map_err(LoadError::Init)?;

        // SAFETY: the function can be called at any time, and its text lives as long as the
        // library.
        let build_info = unsafe { build_info().to_string_lossy() };
        tracing::info!(
            path = % path.display(),
            build_info = % build_info,
            max_free_memory,
            "Loaded the library for columns."
        );
        Ok(Self {
            open,
            next_batch,
            get_key_texts,
            get_stats,
            close,
            max_free_memory,
        })
    }

    /// # Returns
    ///
    /// The limit for free memory that the library was initialized with.
    #[must_use]
    pub const fn max_free_memory(&self) -> u64 {
        self.max_free_memory
    }

    /// Aggregates the events of an archive that match the query, with `engine`.
    ///
    /// # Returns
    ///
    /// The archive's aggregates on success.
    ///
    /// # Errors
    ///
    /// ## Returned directly
    ///
    /// * [`AggregateError::NumValues`] if the engine returns another number of values than the
    ///   query has aggregates.
    ///
    /// ## Forwarded from calls
    ///
    /// * [`ArchiveReader::open`]'s errors.
    /// * [`Engine::aggregate`]'s errors.
    /// * [`Aggregate::check_value`]'s errors, as [`AggregateError::InvalidValue`].
    ///
    /// [`Aggregate::check_value`]:
    ///     clp_rust_utils::task_io::query::aggregation::Aggregate::check_value
    pub fn aggregate_archive(
        &'static self,
        request: &ArchiveRequest,
        engine: &dyn Engine,
    ) -> Result<ArchiveAggregates, AggregateError> {
        let start = RawInstant::now();
        let mut columns: Vec<&AggregateColumn> = Vec::new();
        let aggregates = request.query.aggregates();
        let bound_aggregates: Vec<_> = aggregates
            .iter()
            .map(|aggregate| BoundAggregate {
                function: aggregate.function(),
                column: aggregate.column().map(|column| -> usize {
                    columns
                        .iter()
                        .position(|known| *known == column)
                        .unwrap_or_else(|| -> usize {
                            columns.push(column);
                            columns.len() - 1
                        })
                }),
            })
            .collect();

        let raw_columns: Vec<_> = columns.into_iter().map(RawColumn::from).collect();
        let reader = Arc::new(Mutex::new(ArchiveReader::open(
            self,
            request.location,
            request.archive_id,
            request.query.query(),
            &raw_columns,
        )?));
        let shared_reader: SharedTableReader = Arc::clone(&reader) as _;
        let output = engine.aggregate(&bound_aggregates, &shared_reader)?;
        let reader_stats = reader
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .stats();
        drop(shared_reader);
        drop(reader);
        let total_nanos = start.elapsed_nanos();

        if aggregates.len() != output.values.len() {
            return Err(AggregateError::NumValues {
                expected: aggregates.len(),
                actual: output.values.len(),
            });
        }
        let values = aggregates
            .iter()
            .zip(output.values)
            .map(|(aggregate, value)| aggregate.check_value(value))
            .collect::<Result<_, _>>()?;
        Ok(ArchiveAggregates {
            values,
            stats: combine_stats(reader_stats, output.stats, total_nanos),
        })
    }

    /// Groups the events of an archive that match the query, with `engine`.
    ///
    /// # Returns
    ///
    /// The archive's maps on success.
    ///
    /// # Errors
    ///
    /// ## Forwarded from calls
    ///
    /// * [`ArchiveReader::open`]'s errors.
    /// * [`Engine::group`]'s errors.
    /// * [`KeyParts::new`]'s errors.
    /// * [`create_map`]'s errors.
    pub fn group_archive(
        &'static self,
        request: &GroupRequest,
        engine: &dyn Engine,
    ) -> Result<ArchiveGroups, AggregateError> {
        let start = RawInstant::now();
        let GroupMaps {
            keys: key_paths,
            maps,
            ..
        } = request.query.maps();
        let mut columns: Vec<_> = key_paths
            .iter()
            .map(|path| RawColumn::new(path.as_str(), COLUMN_STRING_KEY))
            .collect();
        let mut number_paths: Vec<&str> = Vec::new();
        let mut aggregates = Vec::new();
        let value_indices: Vec<usize> = maps
            .iter()
            .map(|map| {
                let (function, path) = match &map.value {
                    MapValue::CountAll => (AggregateFunction::Count, None),
                    MapValue::Count(path) => (AggregateFunction::Count, Some(path.as_str())),
                    MapValue::Sum(path) => (AggregateFunction::Sum, Some(path.as_str())),
                };
                let column = path.map(|path| {
                    let index = number_paths
                        .iter()
                        .position(|known| *known == path)
                        .unwrap_or_else(|| {
                            number_paths.push(path);
                            columns.push(RawColumn::new(path, COLUMN_INT64));
                            number_paths.len() - 1
                        });
                    key_paths.len() + index
                });
                let aggregate = BoundAggregate { function, column };
                aggregates
                    .iter()
                    .position(|known| *known == aggregate)
                    .unwrap_or_else(|| {
                        aggregates.push(aggregate);
                        aggregates.len() - 1
                    })
            })
            .collect();
        let keys: Vec<_> = (0..key_paths.len()).collect();

        let reader = Arc::new(Mutex::new(ArchiveReader::open(
            self,
            request.location,
            request.archive_id,
            request.query.query(),
            &columns,
        )?));
        let shared_reader: SharedTableReader = Arc::clone(&reader) as _;
        let output = engine.group(&keys, &aggregates, &shared_reader)?;
        let num_groups = output.keys.first().map_or(0, Vec::len);
        if keys.len() != output.keys.len()
            || aggregates.len() != output.values.len()
            || output
                .keys
                .iter()
                .chain(&output.values)
                .any(|column| num_groups != column.len())
        {
            return Err(AggregateError::InvalidGroups);
        }

        let text_start = RawInstant::now();
        let (key_parts, reader_stats) = {
            let reader = reader.lock().unwrap_or_else(PoisonError::into_inner);
            let key_parts = output
                .keys
                .iter()
                .map(|ids| KeyParts::new(ids, &reader))
                .collect::<Result<Vec<_>, _>>()?;
            (key_parts, reader.stats())
        };
        drop(shared_reader);
        drop(reader);
        let text_nanos = text_start.elapsed_nanos();

        let map_start = RawInstant::now();
        let maps = maps
            .iter()
            .zip(value_indices)
            .map(|(map, value_index)| create_map(map, &output, value_index, &key_parts))
            .collect::<Result<_, _>>()?;
        Ok(ArchiveGroups {
            maps,
            num_groups,
            text_nanos,
            map_nanos: map_start.elapsed_nanos(),
            stats: combine_stats(reader_stats, output.stats, start.elapsed_nanos()),
        })
    }
}

/// The parts of the keys for the strings of a column.
struct KeyParts {
    data: Vec<u8>,

    /// The end of each part in `data`.
    ends: Vec<usize>,

    /// The part of each group.
    indices: Vec<usize>,
}

impl KeyParts {
    /// Factory function.
    ///
    /// # Returns
    ///
    /// The parts for `ids`, which has the ID of each group's string, on success.
    ///
    /// # Errors
    ///
    /// ## Forwarded from calls
    ///
    /// * [`ArchiveReader::append_key_parts`]'s errors.
    fn new(ids: &[Option<i64>], reader: &ArchiveReader) -> Result<Self, ReadError> {
        let mut parts = Self {
            data: Vec::new(),
            ends: Vec::new(),
            indices: Vec::with_capacity(ids.len()),
        };
        append_key_part(&mut parts.data, None);
        parts.ends.push(parts.data.len());

        let mut known: HashMap<i64, usize> = HashMap::new();
        let mut distinct_ids = Vec::new();
        for id in ids {
            parts.indices.push(id.map_or(0, |id| {
                *known.entry(id).or_insert_with(|| {
                    distinct_ids.push(id);
                    distinct_ids.len()
                })
            }));
        }
        reader.append_key_parts(&distinct_ids, &mut parts.data, &mut parts.ends)?;
        Ok(parts)
    }

    /// # Returns
    ///
    /// The part of a group.
    fn get(&self, group: usize) -> &[u8] {
        let index = self.indices[group];
        let begin = index.checked_sub(1).map_or(0, |last| self.ends[last]);
        &self.data[begin..self.ends[index]]
    }
}

/// # Returns
///
/// The map of an archive on success, whose numbers are `output.values[value_index]`.
///
/// # Errors
///
/// ## Returned directly
///
/// * [`AggregateError::InvalidGroups`] if a count is NULL.
///
/// ## Forwarded from calls
///
/// * [`AggregatorMap::add`]'s errors.
/// * [`check_total`]'s errors.
fn create_map(
    description: &GroupMap,
    output: &GroupOutput,
    value_index: usize,
    key_parts: &[KeyParts],
) -> Result<AggregatorMap, AggregateError> {
    let mut map = AggregatorMap::default();
    let mut key = Vec::new();
    for (group, value) in output.values[value_index].iter().enumerate() {
        if let Some(column) = description.not_null
            && output.keys[column][group].is_none()
        {
            continue;
        }
        let number = match (&description.value, value) {
            (_, Some(value)) => *value,
            (MapValue::Sum(_), None) => 0,
            (MapValue::CountAll | MapValue::Count(_), None) => {
                return Err(AggregateError::InvalidGroups);
            }
        };
        key.clear();
        for column in &description.keys {
            key.extend_from_slice(key_parts[*column].get(group));
        }
        map.add(&key, number)?;
    }
    check_total(&map)?;
    Ok(map)
}

/// # Returns
///
/// The statistics of an archive.
const fn combine_stats(
    reader_stats: ReaderStats,
    engine_stats: EngineStats,
    total_nanos: u64,
) -> ArchiveStats {
    ArchiveStats {
        num_schemas_matched: reader_stats.num_schemas_matched,
        num_schemas_scanned: reader_stats.num_schemas_scanned,
        num_rows_scanned: reader_stats.num_rows_scanned,
        num_rows_matched: engine_stats.num_rows_matched,
        num_batches: reader_stats.num_batches,
        total_nanos,
        open_nanos: reader_stats.open_nanos,
        table_nanos: reader_stats.table_nanos,
        filter_nanos: engine_stats.filter_nanos,
        column_nanos: reader_stats.column_nanos,
        aggregation_nanos: engine_stats.aggregation_nanos,
        num_schemas_counted: reader_stats.num_schemas_counted,
        num_values_viewed: reader_stats.num_values_viewed,
        num_values_copied: reader_stats.num_values_copied,
        num_table_bytes_decompressed: reader_stats.num_table_bytes_decompressed,
        num_table_bytes_read: reader_stats.num_table_bytes_read,
    }
}

/// Gets the library of the CLP installation, loading it on the first call. The outcome of the first
/// call is final, and so is its `max_free_memory`.
///
/// # Returns
///
/// The library on success.
///
/// # Errors
///
/// ## Forwarded from calls
///
/// * [`ColumnsLibrary::load`]'s errors.
pub fn library(max_free_memory: u64) -> Result<&'static ColumnsLibrary, &'static LoadError> {
    static LIBRARY: OnceLock<Result<ColumnsLibrary, LoadError>> = OnceLock::new();

    // yscope-linter: allow(errors-doc): the cell holds `ColumnsLibrary::load`'s result.
    LIBRARY
        .get_or_init(|| {
            // SAFETY: a CLP installation has no other library at this path.
            unsafe {
                ColumnsLibrary::load(
                    &clp_home().join("lib").join("libclp_columns.so"),
                    max_free_memory,
                )
            }
        })
        .as_ref()
}

/// An open archive.
struct ArchiveReader {
    library: &'static ColumnsLibrary,
    reader: NonNull<RawReader>,
    columns: Vec<ColumnType>,
    conditions: Vec<Option<Condition>>,
}

impl ArchiveReader {
    /// Factory function.
    ///
    /// # Returns
    ///
    /// The archive on success, whose first columns are `raw_columns`.
    ///
    /// # Errors
    ///
    /// ## Returned directly
    ///
    /// * [`ReadError`] if the library returns no reader or an invalid layout.
    ///
    /// ## Forwarded from calls
    ///
    /// * [`call`]'s errors, as [`ReadError`].
    /// * [`RawLayout::columns`]'s errors.
    /// * [`RawLayout::conditions`]'s errors.
    fn open(
        library: &'static ColumnsLibrary,
        location: &str,
        archive_id: &str,
        search: &SearchQuery,
        raw_columns: &[RawColumn],
    ) -> Result<Self, ReadError> {
        let begin_millisecs = search.time_range.begin_timestamp_millisecs();
        let end_millisecs = search.time_range.end_timestamp_millisecs();
        let mut flags = 0;
        for (is_set, flag) in [
            (begin_millisecs.is_some(), FLAG_HAS_BEGIN),
            (end_millisecs.is_some(), FLAG_HAS_END),
            (search.ignore_case, FLAG_IGNORE_CASE),
        ] {
            if is_set {
                flags |= flag;
            }
        }
        let raw_request = RawRequest {
            source: SOURCE_FILESYSTEM,
            source_reserved: 0,
            location: RawString::from(location),
            archive_id: RawString::from(archive_id),
            query: RawString::from(search.query_string.as_str()),
            begin_millisecs: begin_millisecs.unwrap_or(0),
            end_millisecs: end_millisecs.unwrap_or(0),
            flags,
            reserved: 0,
            columns: raw_columns.as_ptr(),
            num_columns: raw_len(raw_columns.len()),
        };

        let mut reader = std::ptr::null_mut();
        let mut layout = RawLayout::default();
        {
            let _guard = lock_library();
            call(|error| -> i32 {
                // SAFETY: all pointers are valid during the call, including those in the request.
                unsafe {
                    (library.open)(
                        &raw const raw_request,
                        &raw mut reader,
                        &raw mut layout,
                        error,
                    )
                }
            })
            .map_err(to_read_error)?;
        }
        let mut reader = Self {
            library,
            reader: NonNull::new(reader)
                .ok_or_else(|| internal_error("the library returned no reader"))?,
            columns: Vec::new(),
            conditions: Vec::new(),
        };

        // SAFETY: the layout is valid until the reader is closed.
        unsafe {
            reader.columns = layout.columns()?;
            reader.conditions = layout.conditions(&reader.columns)?;
        }
        let has_requested_columns = reader.columns.len() >= raw_columns.len()
            && raw_columns
                .iter()
                .zip(&reader.columns)
                .all(|(requested, actual)| Some(*actual) == column_type(requested.column_type()));
        if !has_requested_columns {
            return Err(internal_error("the library returned other columns"));
        }
        Ok(reader)
    }

    /// Appends the part of a key for the string of each of `ids` to `parts`, and its end to `ends`.
    ///
    /// # Errors
    ///
    /// ## Returned directly
    ///
    /// * [`ReadError`] if the library returns invalid offsets.
    ///
    /// ## Forwarded from calls
    ///
    /// * [`call`]'s errors, as [`ReadError`].
    /// * [`raw_slice`]'s errors.
    fn append_key_parts(
        &self,
        ids: &[i64],
        parts: &mut Vec<u8>,
        ends: &mut Vec<usize>,
    ) -> Result<(), ReadError> {
        if ids.is_empty() {
            return Ok(());
        }
        let mut texts = RawKeyTexts::default();
        let _guard = lock_library();
        call(|error| -> i32 {
            // SAFETY: the reader is open, and all pointers are valid during the call.
            unsafe {
                (self.library.get_key_texts)(
                    self.reader.as_ptr(),
                    ids.as_ptr(),
                    raw_len(ids.len()),
                    &raw mut texts,
                    error,
                )
            }
        })
        .map_err(to_read_error)?;

        // SAFETY: the texts are valid until the next call for this reader, for which the guard of
        // this one has to be dropped.
        let (offsets, data) = unsafe {
            let offsets = raw_slice(texts.offsets, raw_len(ids.len() + 1))?;
            (offsets, raw_slice(texts.data, offsets[ids.len()])?)
        };
        for range in offsets.windows(2) {
            let text = usize::try_from(range[0])
                .ok()
                .zip(usize::try_from(range[1]).ok())
                .and_then(|(begin, end)| data.get(begin..end))
                .ok_or_else(|| internal_error("the library returned invalid texts"))?;
            append_key_part(parts, Some(text));
            ends.push(parts.len());
        }
        Ok(())
    }
}

impl TableReader for ArchiveReader {
    fn columns(&self) -> &[ColumnType] {
        &self.columns
    }

    fn conditions(&self) -> &[Option<Condition>] {
        &self.conditions
    }

    fn next_batch(&mut self, max_num_rows: NonZeroUsize) -> Result<Option<TableBatch>, ReadError> {
        let mut batch = RawBatch::default();
        let mut arrays: Vec<_> = self
            .columns
            .iter()
            .map(|_| FFI_ArrowArray::empty())
            .collect();
        {
            let _guard = lock_library();
            call(|error| -> i32 {
                // SAFETY: the reader is open, and `arrays` has as many arrays as the layout has
                // columns.
                unsafe {
                    (self.library.next_batch)(
                        self.reader.as_ptr(),
                        raw_len(max_num_rows.get()),
                        &raw mut batch,
                        arrays.as_mut_ptr(),
                        raw_len(arrays.len()),
                        error,
                    )
                }
            })
            .map_err(to_read_error)?;
        }
        if 0 == batch.num_rows {
            return Ok(None);
        }

        let invalid_batch = || internal_error("the library returned an invalid batch");
        let num_rows = usize::try_from(batch.num_rows).map_err(|_| invalid_batch())?;
        let condition = usize::try_from(batch.condition).map_err(|_| invalid_batch())?;
        if num_rows > max_num_rows.get() || condition >= self.conditions.len() {
            return Err(invalid_batch());
        }
        let columns = arrays
            .into_iter()
            .zip(&self.columns)
            .map(|(array, column_type)| {
                if array.is_released() {
                    return Ok(None);
                }
                if num_rows != array.len() || 0 != array.null_count() {
                    return Err(invalid_batch());
                }
                // SAFETY: the library returns arrays of this type.
                unsafe { import_array(array, *column_type) }.map(Some)
            })
            .collect::<Result<_, _>>()?;
        Ok(Some(TableBatch {
            num_rows,
            condition,
            columns,
        }))
    }

    fn stats(&self) -> ReaderStats {
        let mut stats = RawStats::default();
        let _guard = lock_library();
        // SAFETY: the reader is open, and the buffer is valid.
        unsafe { (self.library.get_stats)(self.reader.as_ptr(), &raw mut stats) };
        ReaderStats {
            num_schemas_matched: stats.num_schemas_matched,
            num_schemas_scanned: stats.num_schemas_scanned,
            num_schemas_counted: stats.num_schemas_counted,
            num_rows_scanned: stats.num_rows_scanned,
            num_batches: stats.num_batches,
            open_nanos: stats.open_nanos,
            table_nanos: stats.table_nanos,
            column_nanos: stats.column_nanos,
            num_values_viewed: stats.num_values_viewed,
            num_values_copied: stats.num_values_copied,
            num_table_bytes_decompressed: stats.num_table_bytes_decompressed,
            num_table_bytes_read: stats.num_table_bytes_read,
        }
    }
}

impl Drop for ArchiveReader {
    fn drop(&mut self) {
        let _guard = lock_library();
        // SAFETY: nothing uses the reader after this.
        unsafe { (self.library.close)(self.reader.as_ptr()) };
    }
}

// SAFETY: the interface allows a reader to move between threads.
unsafe impl Send for ArchiveReader {}

const ABI_VERSION: u32 = 2;
const COLUMN_INT64: i32 = 0;
const COLUMN_STRING_KEY: i32 = 5;
const LOG_LEVEL_WARNING: i32 = 1;
const SOURCE_FILESYSTEM: i32 = 0;
const FLAG_HAS_BEGIN: u32 = 1;
const FLAG_HAS_END: u32 = 2;
const FLAG_IGNORE_CASE: u32 = 4;
const STATUS_IN_USE: i32 = 9;
const NODE_AND: i32 = 0;
const NODE_OR: i32 = 1;
const NODE_NOT: i32 = 2;
const NODE_COMPARE_INTEGER: i32 = 3;
const NODE_FLOAT64_RANGE: i32 = 4;

const _: () = {
    assert!(80 == size_of::<FFI_ArrowArray>());
    assert!(96 == size_of::<RawRequest>());
    assert!(40 == offset_of!(RawRequest, query));
    assert!(56 == offset_of!(RawRequest, begin_millisecs));
    assert!(72 == offset_of!(RawRequest, flags));
    assert!(80 == offset_of!(RawRequest, columns));
    assert!(40 == size_of::<RawConditionNode>());
    assert!(16 == offset_of!(RawConditionNode, value));
    assert!(16 == size_of::<RawCondition>());
    assert!(32 == size_of::<RawLayout>());
    assert!(16 == size_of::<RawBatch>());
    assert!(16 == size_of::<RawKeyTexts>());
    assert!(96 == size_of::<RawStats>());
};

type AbiVersionFunction = unsafe extern "C" fn() -> u32;
type BuildInfoFunction = unsafe extern "C" fn() -> RawString<'static>;
type InitFunction = unsafe extern "C" fn(*const RawInitOptions, *mut RawError) -> i32;
type OpenFunction = unsafe extern "C" fn(
    *const RawRequest<'_>,
    *mut *mut RawReader,
    *mut RawLayout,
    *mut RawError,
) -> i32;
type NextBatchFunction = unsafe extern "C" fn(
    *mut RawReader,
    u64,
    *mut RawBatch,
    *mut FFI_ArrowArray,
    u64,
    *mut RawError,
) -> i32;
type GetKeyTextsFunction =
    unsafe extern "C" fn(*mut RawReader, *const i64, u64, *mut RawKeyTexts, *mut RawError) -> i32;
type GetStatsFunction = unsafe extern "C" fn(*const RawReader, *mut RawStats);
type CloseFunction = unsafe extern "C" fn(*mut RawReader);

/// Stands for `clp_columns_reader`.
#[repr(C)]
struct RawReader {
    _private: [u8; 0],
}

/// Mirror of `clp_columns_request`, with the fields of `clp_columns_archive`.
///
/// # Type Parameters
///
/// * `'request` - The lifetime of the strings.
#[repr(C)]
struct RawRequest<'request> {
    source: i32,
    source_reserved: i32,
    location: RawString<'request>,
    archive_id: RawString<'request>,
    query: RawString<'request>,
    begin_millisecs: i64,
    end_millisecs: i64,
    flags: u32,
    reserved: u32,
    columns: *const RawColumn<'request>,
    num_columns: u64,
}

/// Mirror of `clp_columns_condition_node`.
#[derive(Clone, Copy)]
#[repr(C)]
struct RawConditionNode {
    kind: i32,
    comparison: i32,
    column: u32,
    num_operands: u32,
    value: i64,
    low: f64,
    high: f64,
}

/// Mirror of `clp_columns_condition`.
#[repr(C)]
struct RawCondition {
    nodes: *const RawConditionNode,
    num_nodes: u64,
}

/// Mirror of `clp_columns_layout`.
#[repr(C)]
struct RawLayout {
    column_types: *const i32,
    num_columns: u64,
    conditions: *const RawCondition,
    num_conditions: u64,
}

impl RawLayout {
    /// # Returns
    ///
    /// The types of the columns on success.
    ///
    /// # Errors
    ///
    /// ## Returned directly
    ///
    /// * [`ReadError`] if a type is unknown.
    ///
    /// ## Forwarded from calls
    ///
    /// * [`raw_slice`]'s errors.
    ///
    /// # Safety
    ///
    /// The pointers must be valid.
    unsafe fn columns(&self) -> Result<Vec<ColumnType>, ReadError> {
        // SAFETY: the caller guarantees it.
        unsafe { raw_slice(self.column_types, self.num_columns) }?
            .iter()
            .map(|raw_type| {
                column_type(*raw_type)
                    .ok_or_else(|| internal_error("the library returned an unknown column type"))
            })
            .collect()
    }

    /// # Returns
    ///
    /// The conditions on success.
    ///
    /// # Errors
    ///
    /// ## Returned directly
    ///
    /// * [`ReadError`] if the nodes of a condition aren't exactly one tree.
    ///
    /// ## Forwarded from calls
    ///
    /// * [`raw_slice`]'s errors.
    /// * [`read_condition`]'s errors.
    ///
    /// # Safety
    ///
    /// The pointers must be valid, including those in the conditions.
    unsafe fn conditions(
        &self,
        columns: &[ColumnType],
    ) -> Result<Vec<Option<Condition>>, ReadError> {
        // SAFETY: the caller guarantees it.
        unsafe { raw_slice(self.conditions, self.num_conditions) }?
            .iter()
            .map(|condition| {
                // SAFETY: as above.
                let mut nodes = unsafe { raw_slice(condition.nodes, condition.num_nodes) }?;
                if nodes.is_empty() {
                    return Ok(None);
                }
                let condition = read_condition(&mut nodes, columns)?;
                if nodes.is_empty() {
                    Ok(Some(condition))
                } else {
                    Err(invalid_condition())
                }
            })
            .collect()
    }
}

impl Default for RawLayout {
    fn default() -> Self {
        Self {
            column_types: std::ptr::null(),
            num_columns: 0,
            conditions: std::ptr::null(),
            num_conditions: 0,
        }
    }
}

/// Mirror of `clp_columns_batch`.
#[derive(Default)]
#[repr(C)]
struct RawBatch {
    num_rows: u64,
    condition: u64,
}

/// Mirror of `clp_columns_key_texts`.
#[repr(C)]
struct RawKeyTexts {
    data: *const u8,
    offsets: *const u64,
}

impl Default for RawKeyTexts {
    fn default() -> Self {
        Self {
            data: std::ptr::null(),
            offsets: std::ptr::null(),
        }
    }
}

/// Mirror of `clp_columns_stats`.
#[derive(Default)]
#[repr(C)]
struct RawStats {
    num_schemas_matched: u64,
    num_schemas_scanned: u64,
    num_schemas_counted: u64,
    num_rows_scanned: u64,
    num_batches: u64,
    open_nanos: u64,
    table_nanos: u64,
    column_nanos: u64,
    num_values_viewed: u64,
    num_values_copied: u64,
    num_table_bytes_decompressed: u64,
    num_table_bytes_read: u64,
}

/// # Returns
///
/// The type for a constant of the interface, or [`None`] if it's unknown.
const fn column_type(raw_type: i32) -> Option<ColumnType> {
    match raw_type {
        COLUMN_INT64 | 2 | COLUMN_STRING_KEY => Some(ColumnType::Int64),
        1 => Some(ColumnType::Float64),
        3 => Some(ColumnType::Boolean),
        _ => None,
    }
}

/// Reads a condition from the front of `nodes`, which are in prefix order.
///
/// # Returns
///
/// The condition on success.
///
/// # Errors
///
/// ## Returned directly
///
/// * [`ReadError`] if the nodes aren't a condition on `columns`.
fn read_condition(
    nodes: &mut &[RawConditionNode],
    columns: &[ColumnType],
) -> Result<Condition, ReadError> {
    let (node, rest) = nodes.split_first().ok_or_else(invalid_condition)?;
    *nodes = rest;
    let column = node.column as usize;
    let column_type = columns.get(column);
    match node.kind {
        NODE_AND | NODE_OR if 2 <= node.num_operands => {
            let operands = (0..node.num_operands)
                .map(|_| read_condition(nodes, columns))
                .collect::<Result<_, _>>()?;
            Ok(if NODE_AND == node.kind {
                Condition::And(operands)
            } else {
                Condition::Or(operands)
            })
        }
        NODE_NOT if 1 == node.num_operands => {
            Ok(Condition::Not(Box::new(read_condition(nodes, columns)?)))
        }
        NODE_COMPARE_INTEGER
            if match column_type {
                Some(ColumnType::Int64) => true,
                Some(ColumnType::Boolean) => [0, 1].contains(&node.value),
                Some(ColumnType::Float64) | None => false,
            } =>
        {
            Ok(Condition::CompareInteger {
                column,
                comparison: match node.comparison {
                    0 => Comparison::Eq,
                    1 => Comparison::Ne,
                    2 => Comparison::Lt,
                    3 => Comparison::Le,
                    4 => Comparison::Gt,
                    5 => Comparison::Ge,
                    _ => return Err(invalid_condition()),
                },
                value: node.value,
            })
        }
        NODE_FLOAT64_RANGE
            if Some(&ColumnType::Float64) == column_type
                && !node.low.is_nan()
                && !node.high.is_nan() =>
        {
            Ok(Condition::Float64Range {
                column,
                low: node.low,
                high: node.high,
            })
        }
        _ => Err(invalid_condition()),
    }
}

/// # Returns
///
/// The array on success.
///
/// # Errors
///
/// ## Forwarded from calls
///
/// * [`from_ffi_and_data_type`]'s errors, as [`ReadError`].
///
/// # Safety
///
/// The array must follow Arrow's C data interface and have the type of `column_type`.
unsafe fn import_array(
    array: FFI_ArrowArray,
    column_type: ColumnType,
) -> Result<ArrayRef, ReadError> {
    let data_type = match column_type {
        ColumnType::Int64 => DataType::Int64,
        ColumnType::Float64 => DataType::Float64,
        ColumnType::Boolean => DataType::UInt8,
    };
    // SAFETY: the caller guarantees it.
    unsafe { from_ffi_and_data_type(array, data_type) }
        .map(make_array)
        .map_err(|error| internal_error(&format!("failed to import an array: {error}")))
}

/// # Returns
///
/// A view of an array of the library on success.
///
/// # Errors
///
/// ## Returned directly
///
/// * [`ReadError`] if a non-empty array has no data.
///
/// # Safety
///
/// `data` must point to `size` elements that don't change during the lifetime `'data`, or be null.
unsafe fn raw_slice<'data, ElementType>(
    data: *const ElementType,
    size: u64,
) -> Result<&'data [ElementType], ReadError> {
    if 0 == size {
        return Ok(&[]);
    }
    let size = usize::try_from(size)
        .map_err(|_| internal_error("the library returned an array that is too large"))?;
    if data.is_null() {
        return Err(internal_error("the library returned an array without data"));
    }
    // SAFETY: the caller guarantees it.
    Ok(unsafe { std::slice::from_raw_parts(data, size) })
}

/// Waits until no other thread calls the library, since it doesn't support overlapping calls.
///
/// # Returns
///
/// A guard that lets other threads wait until it's dropped.
fn lock_library() -> MutexGuard<'static, ()> {
    static CALLS: Mutex<()> = Mutex::new(());
    CALLS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// # Returns
///
/// The error of a failed call as a reader has it.
fn to_read_error(error: CallError) -> ReadError {
    let CallError { status, message } = error;
    let kind = match status {
        Status::InvalidArgument => ReadErrorKind::InvalidArgument,
        Status::InvalidQuery => ReadErrorKind::InvalidQuery,
        Status::Unsupported => ReadErrorKind::Unsupported,
        Status::ArchiveRead => ReadErrorKind::ArchiveRead,
        Status::OutOfMemory => ReadErrorKind::OutOfMemory,
        Status::Internal => ReadErrorKind::Internal,
        Status::Unknown(STATUS_IN_USE) => ReadErrorKind::InUse,
        Status::NumericOverflow | Status::NotInitialized | Status::Unknown(_) => {
            return internal_error(&format!("{status}: {message}"));
        }
    };
    ReadError { kind, message }
}

/// # Returns
///
/// An error of the library.
fn internal_error(message: &str) -> ReadError {
    ReadError {
        kind: ReadErrorKind::Internal,
        message: message.to_owned(),
    }
}

/// # Returns
///
/// The error for a condition that the interface excludes.
fn invalid_condition() -> ReadError {
    internal_error("the library returned an invalid condition")
}

/// Checks that the CPU has the features that the library is compiled for, which are those of the
/// Velox library.
///
/// # Errors
///
/// ## Returned directly
///
/// * [`LoadError::MissingCpuFeature`] if the CPU lacks one of the features.
#[cfg(target_arch = "x86_64")]
fn check_cpu() -> Result<(), LoadError> {
    crate::velox::cpu_features()
        .into_iter()
        .find(|(_, is_supported)| !is_supported)
        .map_or(Ok(()), |(feature, _)| {
            Err(LoadError::MissingCpuFeature { feature })
        })
}

/// Does nothing, since other CPUs can't open the library.
#[cfg(not(target_arch = "x86_64"))]
#[expect(clippy::unnecessary_wraps, reason = "for x86-64 CPUs")]
const fn check_cpu() -> Result<(), LoadError> {
    Ok(())
}

/// Resolves a function of the library.
///
/// # Type Parameters
///
/// * `FunctionType` - The type of the function pointer.
///
/// # Returns
///
/// The function on success.
///
/// # Errors
///
/// ## Forwarded from calls
///
/// * [`Library::get`]'s errors, as [`LoadError::Open`].
///
/// # Safety
///
/// If the library has a function `name`, it must have the type `FunctionType`.
unsafe fn resolve<FunctionType: Copy>(
    library: &'static Library,
    name: &std::ffi::CStr,
) -> Result<FunctionType, LoadError> {
    // SAFETY: the caller guarantees the type.
    let function = unsafe {
        library
            .get::<FunctionType>(name.to_bytes_with_nul())
            .map_err(LoadError::Open)
    }?;
    Ok(*function)
}

#[cfg(all(test, target_arch = "x86_64"))]
mod tests {
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::path::PathBuf;

    use anyhow::Context;
    use clp_aggregation_engine::DataFusionEngine;
    use clp_aggregation_engine::Engine;
    use clp_aggregation_engine::EngineError;
    use clp_aggregation_engine::EngineOutput;
    use clp_aggregation_engine::EngineStats;
    use clp_aggregation_engine::LoopEngine;
    use clp_aggregation_engine::ReadErrorKind;
    use clp_aggregation_engine::SharedTableReader;
    use clp_rust_utils::dataset::DatasetName;
    use clp_rust_utils::dataset::NonEmptyDatasetNames;
    use clp_rust_utils::job_config::SearchQuery;
    use clp_rust_utils::job_config::TimeRange;
    use clp_rust_utils::task_io::query::aggregation::Aggregate;
    use clp_rust_utils::task_io::query::aggregation::AggregateColumn;
    use clp_rust_utils::task_io::query::aggregation::AggregateColumnType;
    use clp_rust_utils::task_io::query::aggregation::AggregateValue;
    use clp_rust_utils::task_io::query::aggregation::AggregationEngine;
    use clp_rust_utils::task_io::query::aggregation::AggregationQuery;
    use clp_rust_utils::task_io::query::grouping::GroupAggregate;
    use clp_rust_utils::task_io::query::grouping::GroupQuery;
    use clp_rust_utils::types::non_empty_string::ExpectedNonEmpty;
    use non_empty_string::NonEmptyString;

    use super::AggregateError;
    use super::AggregatorMap;
    use super::AggregatorMapError;
    use super::ArchiveAggregates;
    use super::ArchiveGroups;
    use super::ArchiveRequest;
    use super::ArchiveStats;
    use super::BoundAggregate;
    use super::ColumnsLibrary;
    use super::GroupRequest;
    use super::LoadError;
    use crate::test_utils::build_columns_stub;
    use crate::velox::VeloxLibrary;

    /// Archives for a stand-in for the library.
    struct Archives {
        directory: tempfile::TempDir,
        library: &'static ColumnsLibrary,
    }

    impl Archives {
        /// Factory function.
        ///
        /// # Returns
        ///
        /// A directory for archives and a newly built stand-in on success.
        ///
        /// # Errors
        ///
        /// ## Forwarded from calls
        ///
        /// * [`tempfile::tempdir`]'s errors.
        /// * [`build_columns_stub`]'s errors.
        /// * [`ColumnsLibrary::load`]'s errors.
        fn new() -> anyhow::Result<Self> {
            let directory = tempfile::tempdir()?;
            let path = build_columns_stub(directory.path(), "clp_columns", &[])?;
            // SAFETY: the stand-in implements the interface.
            let library = unsafe { ColumnsLibrary::load(&path, 0) }?;
            Ok(Self {
                directory,
                library: Box::leak(Box::new(library)),
            })
        }

        /// Aggregates an archive that has `content`.
        ///
        /// # Returns
        ///
        /// The archive's aggregates on success.
        ///
        /// # Errors
        ///
        /// ## Forwarded from calls
        ///
        /// * [`ColumnsLibrary::aggregate_archive`]'s errors.
        ///
        /// # Panics
        ///
        /// Panics if the archive can't be written.
        fn aggregate(
            &self,
            content: &str,
            query: &AggregationQuery,
            engine: &dyn Engine,
        ) -> Result<ArchiveAggregates, AggregateError> {
            let location = self.directory.path().join("archive");
            std::fs::write(&location, content).expect("the directory is writable");
            self.library.aggregate_archive(
                &ArchiveRequest {
                    location: location.to_str().expect("the path is valid Unicode"),
                    archive_id: "the-id",
                    query,
                },
                engine,
            )
        }

        /// Aggregates an archive that has `content`, which must fail.
        ///
        /// # Returns
        ///
        /// The error.
        ///
        /// # Panics
        ///
        /// Panics if the archive can be aggregated.
        fn error(&self, content: &str, engine: &dyn Engine) -> AggregateError {
            self.aggregate(content, &all_functions(), engine)
                .expect_err("the archive can't be aggregated")
        }
    }

    /// An engine that returns a fixed output.
    struct FixedEngine(Vec<AggregateValue>);

    impl Engine for FixedEngine {
        fn aggregate(
            &self,
            _aggregates: &[BoundAggregate],
            _reader: &SharedTableReader,
        ) -> Result<EngineOutput, EngineError> {
            Ok(EngineOutput {
                values: self.0.clone(),
                stats: EngineStats {
                    num_rows_matched: 20,
                    filter_nanos: 21,
                    aggregation_nanos: 22,
                },
            })
        }
    }

    #[test]
    fn engines_aggregate_the_tables_of_the_library() -> anyhow::Result<()> {
        let archives = Archives::new()?;
        // The columns are `a`, `b`, an integer and a boolean.
        let tables = "table 0 3 5,-6,7 1.5,nan,-0.5 1,2,3 0,1,1\ntable 1 2 - 9,8 - -\ntable 2 4 \
                      1,2,3,4 - 9,9,1,9 1,1,0,0";
        for (conditions, [count, count_a, sum_a], [min_b, max_b]) in [
            (
                "condition\ncondition\ncondition",
                [9, 7, 16],
                [-0.5, f64::NAN],
            ),
            (
                "condition int:2:4:1\ncondition\ncondition and:2 int:2:0:9 or:2 int:3:0:1 \
                 int:0:5:4",
                [7, 5, 8],
                [-0.5, f64::NAN],
            ),
            (
                "condition float:1:-1:1.5\ncondition float:1:8.5:9\ncondition not:1 int:3:1:0",
                [5, 4, 19],
                [-0.5, 9.0],
            ),
        ] {
            let ArchiveAggregates { values, stats } = archives.aggregate(
                &format!("layout 0 3\n{conditions}\n{tables}"),
                &all_functions(),
                &DataFusionEngine::default(),
            )?;
            let expected = [
                AggregateValue::Int64(count),
                AggregateValue::Int64(count_a),
                AggregateValue::Int64(sum_a),
                AggregateValue::Float64(min_b),
                AggregateValue::Float64(max_b),
            ];
            assert!(are_equal(&values, &expected), "{conditions}: {values:?}");
            assert_eq!(stats.num_rows_matched, u64::try_from(count)?);
        }

        let integers = aggregation(vec![
            Aggregate::CountAll,
            Aggregate::Sum(column("a", AggregateColumnType::Bigint)),
            Aggregate::Max(column("t", AggregateColumnType::Timestamp)),
        ]);
        for engine in [
            &DataFusionEngine::default() as &dyn Engine,
            &LoopEngine::default(),
        ] {
            assert_eq!(
                archives
                    .aggregate(
                        "condition or:2 int:0:2:0 int:1:3:-7\ntable 0 4 -1,2,3,4 -6,-7,-8,-2",
                        &integers,
                        engine
                    )?
                    .values,
                [3, 4, -6].map(AggregateValue::Int64)
            );
        }
        Ok(())
    }

    /// # Returns
    ///
    /// The pairs of a map in the order of their keys.
    fn pairs(map: &AggregatorMap) -> Vec<(Vec<u8>, i64)> {
        let mut pairs: Vec<_> = map
            .iter()
            .map(|(key, number)| (key.to_vec(), number))
            .collect();
        pairs.sort_unstable();
        pairs
    }

    #[test]
    fn archives_become_maps_by_the_texts_of_their_keys() -> anyhow::Result<()> {
        let archives = Archives::new()?;
        let path = |path: &str| NonEmptyString::new(path.to_owned()).expect("the path isn't empty");
        let query = |group_by: &[&str], aggregates| {
            GroupQuery::new(
                search_query(),
                group_by.iter().copied().map(path).collect(),
                aggregates,
                None,
                None,
                AggregationEngine::DataFusion,
            )
        };
        let location = archives.directory.path().join("archive");
        let group = |content: &str, query: &GroupQuery, engine: &dyn Engine| {
            std::fs::write(&location, content).expect("the directory is writable");
            archives.library.group_archive(
                &GroupRequest {
                    location: location.to_str().expect("the path is valid Unicode"),
                    archive_id: "the-id",
                    query,
                },
                engine,
            )
        };
        let engines = [
            &DataFusionEngine::default() as &dyn Engine,
            &LoopEngine::default(),
        ];

        // The columns are the keys `g` and `d`, and the integer `x`.
        let all = query(
            &["g"],
            vec![
                GroupAggregate::Sum(path("x")),
                GroupAggregate::CountAll,
                GroupAggregate::CountDistinct(path("d")),
            ],
        )?;
        let content = "condition\ntable 0 4 0,1,5,5 5,5,5,6 1,2,3,-3\ntable 0 2 5,0 7,7 -\ntable \
                       0 1 - - 9\ntable 0 1 - - -\ntable 0 1 7 - -\ntable 0 1 1000 5 8";
        for engine in engines {
            let ArchiveGroups {
                maps, num_groups, ..
            } = group(content, &all, engine)?;
            assert_eq!(num_groups, 9);
            let long = pairs(&maps[0]).pop().expect("there are groups").0;
            assert_eq!(long.len(), 1000);
            let numbers = |sums: [i64; 6]| -> Vec<(Vec<u8>, i64)> {
                [
                    b"\0\0\0\x01".as_slice(),
                    b"\0\x01",
                    b"a\0\xffb\0\x01",
                    b"key 5\0\x01",
                    b"key 7\0\x01",
                    &long,
                ]
                .into_iter()
                .map(<[u8]>::to_vec)
                .zip(sums)
                .collect()
            };
            assert_eq!(pairs(&maps[0]), numbers([9, 1, 2, 0, 0, 8]));
            assert_eq!(pairs(&maps[1]), numbers([1, 1, 1, 2, 0, 1]));
            assert_eq!(pairs(&maps[2]), numbers([2, 2, 1, 3, 1, 1]));
            let distinct = pairs(&maps[3]);
            assert_eq!(distinct.len(), 9);
            assert_eq!(
                distinct[..5],
                [
                    (b"\0\0\0\x01\0\0\0\x01".to_vec(), 2),
                    (b"\0\x01key 5\0\x01".to_vec(), 1),
                    (b"\0\x01key 7\0\x01".to_vec(), 1),
                    (b"a\0\xffb\0\x01key 5\0\x01".to_vec(), 1),
                    (b"key 5\0\x01key 5\0\x01".to_vec(), 1),
                ]
            );
        }

        let distinct = query(&[], vec![GroupAggregate::CountDistinct(path("d"))])?;
        for engine in engines {
            let groups = group("condition\ntable 0 3 5,0,5\ntable 0 2 -", &distinct, engine)?;
            assert_eq!(
                pairs(&groups.maps[0]),
                [(b"\0\x01".to_vec(), 1), (b"key 5\0\x01".to_vec(), 2)]
            );
            assert_eq!(pairs(&group("", &distinct, engine)?.maps[0]), []);

            let error = group("condition\ntable 0 1 -1", &distinct, engine)
                .expect_err("the key has no text");
            assert_eq!(error.to_string(), "ARCHIVE_READ: a key has no text");
        }

        let sum = query(&["g"], vec![GroupAggregate::Sum(path("x"))])?;
        for engine in engines {
            for values in [
                "9223372036854775807,-1",
                "4611686018427387904,-4611686018427387904",
            ] {
                let content = format!("condition\ntable 0 2 5,6 {values}");
                let error = group(&content, &sum, engine).expect_err("the total is too large");
                assert!(
                    matches!(error, AggregateError::Map(AggregatorMapError::Overflow)),
                    "{error:?}"
                );
            }
            let error = group(
                "condition\ntable 0 2 5,5 9223372036854775807,1",
                &sum,
                engine,
            )
            .expect_err("the sum is too large");
            assert!(
                matches!(error, AggregateError::Engine(EngineError::Overflow)),
                "{error:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn statistics_of_the_library_and_the_engine_are_combined() -> anyhow::Result<()> {
        let archives = Archives::new()?;
        let ArchiveAggregates { values, stats } = archives.aggregate(
            "",
            &aggregation(vec![Aggregate::CountAll]),
            &FixedEngine(vec![AggregateValue::Int64(7)]),
        )?;
        assert_eq!(values, [AggregateValue::Int64(7)]);
        assert!(0 < stats.total_nanos);
        assert_eq!(
            stats,
            ArchiveStats {
                num_schemas_matched: 1,
                num_schemas_scanned: 2,
                num_schemas_counted: 3,
                num_rows_scanned: 4,
                num_batches: 5,
                open_nanos: 6,
                table_nanos: 7,
                column_nanos: 8,
                num_values_viewed: 9,
                num_values_copied: 10,
                num_table_bytes_decompressed: 11,
                num_table_bytes_read: 12,
                num_rows_matched: 20,
                filter_nanos: 21,
                aggregation_nanos: 22,
                total_nanos: stats.total_nanos,
            }
        );
        Ok(())
    }

    #[test]
    fn library_receives_the_whole_request_with_each_column_once() -> anyhow::Result<()> {
        let archives = Archives::new()?;
        let a = column("a", AggregateColumnType::Bigint);
        let query = AggregationQuery::new(
            SearchQuery {
                query_string: NonEmptyString::from_static_str("a: \"\u{e9}\""),
                time_range: TimeRange::new(Some(-5), Some(6))?,
                ignore_case: true,
                ..search_query()
            },
            vec![
                Aggregate::Count(a.clone()),
                Aggregate::CountAll,
                Aggregate::Sum(column("a", AggregateColumnType::Double)),
                Aggregate::Min(column("t.$date", AggregateColumnType::Timestamp)),
                Aggregate::Max(a),
            ],
        )?;
        let echo = |query| {
            archives
                .aggregate("echo", query, &LoopEngine::default())
                .expect_err("the library returns the request as an error")
                .to_string()
        };
        assert_eq!(
            echo(&query),
            "INTERNAL: source=0 id=the-id query=a: \"\u{e9}\" begin=-5 end=6 flags=7 reserved=0,0 \
             column=a:0 column=a:1 column=t.$date:2"
        );
        assert_eq!(
            echo(&aggregation(vec![Aggregate::CountAll])),
            "INTERNAL: source=0 id=the-id query=* begin=0 end=0 flags=0 reserved=0,0"
        );
        Ok(())
    }

    #[test]
    fn every_failure_of_the_library_is_an_error_with_its_message() -> anyhow::Result<()> {
        let archives = Archives::new()?;
        for (status, kind, expected) in [
            (
                1,
                ReadErrorKind::InvalidArgument,
                "INVALID_ARGUMENT: the r\u{e9}ason",
            ),
            (
                2,
                ReadErrorKind::InvalidQuery,
                "INVALID_QUERY: the r\u{e9}ason",
            ),
            (
                3,
                ReadErrorKind::Unsupported,
                "UNSUPPORTED: the r\u{e9}ason",
            ),
            (
                4,
                ReadErrorKind::ArchiveRead,
                "ARCHIVE_READ: the r\u{e9}ason",
            ),
            (
                6,
                ReadErrorKind::OutOfMemory,
                "OUT_OF_MEMORY: the r\u{e9}ason",
            ),
            (7, ReadErrorKind::Internal, "INTERNAL: the r\u{e9}ason"),
            (
                8,
                ReadErrorKind::Internal,
                "INTERNAL: NOT_INITIALIZED: the r\u{e9}ason",
            ),
            (9, ReadErrorKind::InUse, "IN_USE: the r\u{e9}ason"),
            (
                10,
                ReadErrorKind::Internal,
                "INTERNAL: unknown status 10: the r\u{e9}ason",
            ),
        ] {
            for content in [
                format!("status {status} the r\u{e9}ason"),
                format!("condition\ntable 0 1 5 5\nfail {status} the r\u{e9}ason"),
            ] {
                let error = archives.error(&content, &DataFusionEngine::default());
                assert_eq!(error.to_string(), expected);
                let AggregateError::Engine(EngineError::Read(error)) = error else {
                    anyhow::bail!("expected a failed read, got {error:?}");
                };
                assert_eq!(error.kind, kind);
            }
        }
        let error = archives.error(
            "condition\ntable 0 3 9223372036854775807,1,-5 -",
            &DataFusionEngine::default(),
        );
        assert!(
            matches!(error, AggregateError::Engine(EngineError::Overflow)),
            "{error:?}"
        );
        assert_eq!(
            error.to_string(),
            "NUMERIC_OVERFLOW: a sum is outside the range of a 64-bit integer"
        );
        Ok(())
    }

    #[test]
    fn layouts_and_batches_that_the_interface_excludes_are_errors() -> anyhow::Result<()> {
        let archives = Archives::new()?;
        for content in [
            "raw_layout",
            "raw_layout 0",
            "raw_layout 1 1",
            "layout 4",
            "condition and:1 int:0:0:0",
            "condition or:0",
            "condition not:2 int:0:0:0 int:0:0:0",
            "condition and:2 int:0:0:0",
            "condition int:0:0:0 int:0:0:0",
            "condition int:0:6:0",
            "condition int:1:0:0",
            "condition int:2:0:0",
            "layout 3\ncondition int:2:0:2",
            "condition float:0:0:0",
            "condition float:1:nan:0",
            "condition other",
            "table 0 1 1 1",
            "condition\ntable 1 1 1 1",
        ] {
            let error = archives.error(content, &DataFusionEngine::default());
            assert!(
                matches!(
                    &error,
                    AggregateError::Engine(EngineError::Read(error))
                        if ReadErrorKind::Internal == error.kind
                ),
                "{content}: {error:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn values_that_an_archive_cannot_have_are_errors() -> anyhow::Result<()> {
        let archives = Archives::new()?;
        let count = aggregation(vec![Aggregate::CountAll]);
        let error = |values| {
            archives
                .aggregate("", &count, &FixedEngine(values))
                .expect_err("the values are wrong")
        };
        for value in [AggregateValue::Null, AggregateValue::Float64(1.0)] {
            let error = error(vec![value]);
            assert!(
                matches!(error, AggregateError::InvalidValue(_)),
                "{error:?}"
            );
        }
        for values in [vec![], vec![AggregateValue::Int64(1); 2]] {
            let error = error(values);
            assert!(
                matches!(error, AggregateError::NumValues { expected: 1, .. }),
                "{error:?}"
            );
        }
        Ok(())
    }

    /// Compares the engines with Velox on every archive in the directory
    /// `CLP_AGGREGATION_TEST_ARCHIVES`, for every query in the file `CLP_AGGREGATION_TEST_QUERIES`,
    /// with the libraries in the directory `CLP_AGGREGATION_TEST_LIBRARIES`.
    #[test]
    #[ignore = "needs the libraries, archives and queries"]
    #[expect(clippy::too_many_lines, reason = "a single comparison")]
    fn engines_equal_velox_on_archives() -> anyhow::Result<()> {
        let path = |name: &str| -> anyhow::Result<PathBuf> {
            Ok(std::env::var_os(name).context(name.to_owned())?.into())
        };
        let libraries = path("CLP_AGGREGATION_TEST_LIBRARIES")?;
        // SAFETY: the libraries implement the interfaces.
        let (velox, columns) = unsafe {
            (
                VeloxLibrary::load(&libraries.join("libclp_velox.so"), 0)?,
                ColumnsLibrary::load(&libraries.join("libclp_columns.so"), 0)?,
            )
        };
        let columns: &'static ColumnsLibrary = Box::leak(Box::new(columns));
        let mut archives = std::fs::read_dir(path("CLP_AGGREGATION_TEST_ARCHIVES")?)?
            .map(|entry| Ok(entry?.path()))
            .collect::<std::io::Result<Vec<_>>>()?;
        archives.sort();
        let queries: serde_json::Value =
            serde_json::from_reader(std::fs::File::open(path("CLP_AGGREGATION_TEST_QUERIES")?)?)?;

        let engines: [(&str, &dyn Engine); 2] = [
            ("datafusion", &DataFusionEngine::default()),
            ("loop", &LoopEngine::default()),
        ];
        let mut num_differences = 0;
        let mut num_runs = 0;
        let mut velox_errors: BTreeMap<String, usize> = BTreeMap::new();
        let mut num_not_null = 0;
        let mut num_refused = 0;
        for query in queries["queries"].as_array().context("queries")? {
            let id = &query["id"];
            let time = |bound: &str| query["time_range_ms"][bound].as_i64();
            let aggregation = AggregationQuery::new(
                SearchQuery {
                    query_string: NonEmptyString::new(
                        query["kql"].as_str().context("kql")?.to_owned(),
                    )
                    .map_err(|_| anyhow::anyhow!("{id}: the query is empty"))?,
                    time_range: TimeRange::new(time("begin"), time("end"))?,
                    ..search_query()
                },
                query["aggregates"]
                    .as_array()
                    .context("aggregates")?
                    .iter()
                    .map(read_aggregate)
                    .collect::<anyhow::Result<_>>()?,
            )?;
            let mut totals = [vec![], vec![], vec![]];
            let mut nanos = [[0; 5]; 3];
            for archive in &archives {
                let request = ArchiveRequest {
                    location: archive.to_str().context("path")?,
                    archive_id: "",
                    query: &aggregation,
                };
                let expected = velox.aggregate_archive(&request);
                match &expected {
                    Ok(expected) => {
                        totals[0].push(expected.values.clone());
                        add_nanos(&mut nanos[0], &expected.stats);
                        num_not_null += expected
                            .values
                            .iter()
                            .filter(|value| AggregateValue::Null != **value)
                            .count();
                    }
                    Err(error) => *velox_errors.entry(error_kind(error)).or_default() += 1,
                }
                for (i, (name, engine)) in engines.iter().enumerate() {
                    num_runs += 1;
                    let actual = columns.aggregate_archive(&request, *engine);
                    let is_equal = match (&expected, &actual) {
                        (_, Err(AggregateError::Engine(EngineError::Unsupported(_))))
                            if "loop" == *name =>
                        {
                            num_refused += 1;
                            true
                        }
                        (Ok(expected), Ok(actual)) => {
                            totals[i + 1].push(actual.values.clone());
                            add_nanos(&mut nanos[i + 1], &actual.stats);
                            are_equal(&expected.values, &actual.values)
                                && counters(&expected.stats) == counters(&actual.stats)
                        }
                        (Err(expected), Err(actual)) => error_kind(expected) == error_kind(actual),
                        _ => false,
                    };
                    if !is_equal {
                        num_differences += 1;
                        println!(
                            "{id} {} {name}: {actual:?}, but Velox: {expected:?}",
                            archive.display()
                        );
                    }
                }
            }
            if let Some(expected) = query["expected"]["values"].as_array() {
                let expected: Vec<_> = expected.iter().map(serde_json::Value::as_i64).collect();
                for (values, name) in totals.iter().zip(["velox", "datafusion", "loop"]) {
                    let actual = combine(aggregation.aggregates(), values);
                    if archives.len() != values.len() || expected != actual {
                        num_differences += 1;
                        println!("{id} {name}: {actual:?} in total instead of {expected:?}");
                    }
                }
                println!(
                    "{id} total/open/table/filter+column/aggregation in ms: {:?}",
                    nanos.map(|nanos| nanos.map(|nanos| nanos / 1_000_000))
                );
            }
        }
        println!(
            "{num_runs} runs, {num_not_null} values of Velox that aren't null, errors of Velox: \
             {velox_errors:?}, {num_refused} refused by the loop, {num_differences} differences"
        );
        assert_eq!(num_differences, 0);
        Ok(())
    }

    #[test]
    fn library_that_cannot_be_used_is_an_error() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let load = |path: &Path| {
            // SAFETY: every file that the test creates implements the interface, except for what
            // `ColumnsLibrary::load` checks.
            unsafe { ColumnsLibrary::load(path, 0) }.expect_err("the library can't be used")
        };

        let path = directory.path().join("missing.so");
        assert_eq!(
            load(&path).to_string(),
            format!(
                "this worker was built without the library for columns: `{}` not found",
                path.display()
            )
        );
        let path = directory.path().join("text.so");
        std::fs::write(&path, "text")?;
        assert!(matches!(load(&path), LoadError::Open(_)));
        let path = build_columns_stub(directory.path(), "version", &["-DSTUB_ABI_VERSION=9"])?;
        assert!(matches!(load(&path), LoadError::AbiVersion { actual: 9 }));
        let path = build_columns_stub(
            directory.path(),
            "incomplete",
            &["-DSTUB_WITHOUT_BUILD_INFO"],
        )?;
        assert!(matches!(load(&path), LoadError::Open(_)));
        let path = build_columns_stub(directory.path(), "init", &["-DSTUB_INIT_STATUS=7"])?;
        assert_eq!(
            load(&path).to_string(),
            "failed to initialize the library for columns: INTERNAL: the stub can't be initialized"
        );
        Ok(())
    }

    /// # Returns
    ///
    /// A column.
    fn column(path: &'static str, column_type: AggregateColumnType) -> AggregateColumn {
        AggregateColumn {
            path: NonEmptyString::from_static_str(path),
            column_type,
        }
    }

    /// # Returns
    ///
    /// COUNT(*), COUNT(a), SUM(a), MIN(b) and MAX(b), where `a` has integers and `b` floats.
    fn all_functions() -> AggregationQuery {
        let a = column("a", AggregateColumnType::Bigint);
        let b = column("b", AggregateColumnType::Double);
        aggregation(vec![
            Aggregate::CountAll,
            Aggregate::Count(a.clone()),
            Aggregate::Sum(a),
            Aggregate::Min(b.clone()),
            Aggregate::Max(b),
        ])
    }

    /// # Returns
    ///
    /// A query that matches every event of the default dataset.
    fn search_query() -> SearchQuery {
        SearchQuery {
            datasets: NonEmptyDatasetNames::try_from(vec![DatasetName::default()])
                .expect("there is a dataset"),
            query_string: NonEmptyString::from_static_str("*"),
            time_range: TimeRange::default(),
            ignore_case: false,
        }
    }

    /// # Returns
    ///
    /// The aggregates over every event of the default dataset.
    fn aggregation(aggregates: Vec<Aggregate>) -> AggregationQuery {
        AggregationQuery::new(search_query(), aggregates).expect("the aggregates are valid")
    }

    /// # Returns
    ///
    /// The aggregate that a file with queries describes on success.
    ///
    /// # Errors
    ///
    /// ## Returned directly
    ///
    /// * [`anyhow::Error`] if the description is incomplete or the function is unknown.
    fn read_aggregate(aggregate: &serde_json::Value) -> anyhow::Result<Aggregate> {
        let function = aggregate["function"].as_str().context("function")?;
        let Some(path) = aggregate["column"].as_str() else {
            return Ok(Aggregate::CountAll);
        };
        let column = AggregateColumn {
            path: NonEmptyString::new(path.to_owned())
                .map_err(|_| anyhow::anyhow!("the path is empty"))?,
            column_type: aggregate["column_type"]
                .as_str()
                .context("column_type")?
                .to_lowercase()
                .parse()?,
        };
        Ok(match function {
            "count" => Aggregate::Count(column),
            "sum" => Aggregate::Sum(column),
            "min" => Aggregate::Min(column),
            "max" => Aggregate::Max(column),
            _ => anyhow::bail!("unknown function {function}"),
        })
    }

    /// # Returns
    ///
    /// Whether the values are equal in every bit, where all NaNs are equal.
    fn are_equal(lhs: &[AggregateValue], rhs: &[AggregateValue]) -> bool {
        lhs.len() == rhs.len()
            && lhs.iter().zip(rhs).all(|values| match values {
                (AggregateValue::Float64(lhs), AggregateValue::Float64(rhs)) => {
                    lhs.to_bits() == rhs.to_bits() || (lhs.is_nan() && rhs.is_nan())
                }
                (lhs, rhs) => lhs == rhs,
            })
    }

    /// # Returns
    ///
    /// The part of the error's message before the first colon, which is the status of the library.
    fn error_kind(error: &impl std::fmt::Display) -> String {
        let message = error.to_string();
        message
            .split_once(':')
            .map_or(message.as_str(), |(kind, _)| kind)
            .to_owned()
    }

    /// # Returns
    ///
    /// The numbers that must not depend on the engine.
    const fn counters(stats: &ArchiveStats) -> [u64; 5] {
        [
            stats.num_schemas_matched,
            stats.num_schemas_scanned,
            stats.num_schemas_counted,
            stats.num_rows_scanned,
            stats.num_rows_matched,
        ]
    }

    /// Adds the times of an archive to `nanos`.
    fn add_nanos(nanos: &mut [u64; 5], stats: &ArchiveStats) {
        for (sum, value) in nanos.iter_mut().zip([
            stats.total_nanos,
            stats.open_nanos,
            stats.table_nanos,
            stats.filter_nanos + stats.column_nanos,
            stats.aggregation_nanos,
        ]) {
            *sum += value;
        }
    }

    /// # Returns
    ///
    /// The integers that the aggregators have after the updates of all archives.
    fn combine(aggregates: &[Aggregate], archives: &[Vec<AggregateValue>]) -> Vec<Option<i64>> {
        aggregates
            .iter()
            .enumerate()
            .map(|(i, aggregate)| {
                let values = archives.iter().filter_map(|values| match values[i] {
                    AggregateValue::Int64(value) => Some(value),
                    AggregateValue::Null | AggregateValue::Float64(_) => None,
                });
                match aggregate {
                    Aggregate::Min(_) => values.min(),
                    Aggregate::Max(_) => values.max(),
                    Aggregate::CountAll | Aggregate::Count(_) => Some(values.sum()),
                    Aggregate::Sum(_) => values.reduce(|lhs, rhs| lhs + rhs),
                }
            })
            .collect()
    }
}
