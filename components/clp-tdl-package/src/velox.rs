//! The library that aggregates archives with Velox: loading it, and calling its C interface, which
//! `components/clp-velox/include/clp_velox/clp_velox.h` defines.

use std::ffi::c_char;
use std::fmt::Display;
use std::fmt::Formatter;
use std::marker::PhantomData;
use std::mem::offset_of;
use std::path::Path;
use std::path::PathBuf;
use std::sync::OnceLock;

use clp_rust_utils::task_io::query::aggregation::AggregateColumn;
use clp_rust_utils::task_io::query::aggregation::AggregateColumnType;
use clp_rust_utils::task_io::query::aggregation::AggregateFunction;
use clp_rust_utils::task_io::query::aggregation::AggregateValue;
use clp_rust_utils::task_io::query::aggregation::AggregationQuery;
use clp_rust_utils::task_io::query::aggregation::RowFilter;
use libloading::os::unix::Library;
use libloading::os::unix::RTLD_LOCAL;
use libloading::os::unix::RTLD_NOW;

use crate::common::clp_home;

/// An error loading the library.
#[derive(Debug, thiserror::Error)]
pub enum LoadError {
    #[error("this worker was built without Velox: `{}` not found", path.display())]
    NotFound { path: PathBuf },

    #[error("the Velox library needs a CPU with `{feature}`")]
    #[cfg_attr(
        not(target_arch = "x86_64"),
        expect(dead_code, reason = "for x86-64 CPUs")
    )]
    MissingCpuFeature { feature: &'static str },

    #[error("the Velox library needs an x86-64 CPU")]
    #[cfg_attr(target_arch = "x86_64", expect(dead_code, reason = "for other CPUs"))]
    UnsupportedArchitecture,

    #[error("failed to load the Velox library: {0}")]
    Open(libloading::Error),

    #[error("the Velox library has version {actual} of the interface instead of {ABI_VERSION}")]
    AbiVersion { actual: u32 },

    #[error("failed to initialize the Velox library: {0}")]
    Init(CallError),
}

/// A call of the library that didn't succeed.
#[derive(Debug, thiserror::Error)]
#[error("{status}: {message}")]
pub struct CallError {
    pub status: Status,
    pub message: String,
}

/// An error aggregating an archive.
#[derive(Debug, thiserror::Error)]
pub enum AggregateError {
    #[error(transparent)]
    Call(#[from] CallError),

    #[error("the Velox library returned a value of the unknown kind {kind}")]
    UnknownValueKind { kind: i32 },

    #[error("the Velox library returned an invalid value: {0}")]
    InvalidValue(clp_rust_utils::task_io::query::aggregation::Error),
}

/// Why a call of the library failed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Status {
    InvalidArgument,
    InvalidQuery,
    Unsupported,
    ArchiveRead,
    NumericOverflow,
    OutOfMemory,
    Internal,
    NotInitialized,
    Unknown(i32),
}

impl From<i32> for Status {
    fn from(code: i32) -> Self {
        match code {
            1 => Self::InvalidArgument,
            2 => Self::InvalidQuery,
            3 => Self::Unsupported,
            4 => Self::ArchiveRead,
            5 => Self::NumericOverflow,
            6 => Self::OutOfMemory,
            7 => Self::Internal,
            8 => Self::NotInitialized,
            code => Self::Unknown(code),
        }
    }
}

impl Display for Status {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::InvalidArgument => "INVALID_ARGUMENT",
            Self::InvalidQuery => "INVALID_QUERY",
            Self::Unsupported => "UNSUPPORTED",
            Self::ArchiveRead => "ARCHIVE_READ",
            Self::NumericOverflow => "NUMERIC_OVERFLOW",
            Self::OutOfMemory => "OUT_OF_MEMORY",
            Self::Internal => "INTERNAL",
            Self::NotInitialized => "NOT_INITIALIZED",
            Self::Unknown(code) => return write!(formatter, "unknown status {code}"),
        })
    }
}

/// An archive to aggregate.
///
/// # Type Parameters
///
/// * `'request` - The lifetime of the borrowed location, ID and query.
pub struct ArchiveRequest<'request> {
    /// The path of the archive's file or directory.
    pub location: &'request str,

    /// The ID that the library's messages name.
    pub archive_id: &'request str,

    pub query: &'request AggregationQuery,
}

/// The aggregates of one archive.
#[derive(Debug, PartialEq)]
pub struct ArchiveAggregates {
    /// The value of each aggregate, in the order of the query.
    pub values: Vec<AggregateValue>,

    pub stats: ArchiveStats,
}

/// What aggregating an archive took. Mirror of `clp_velox_stats`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct ArchiveStats {
    pub num_schemas_matched: u64,
    pub num_schemas_scanned: u64,
    pub num_rows_scanned: u64,
    pub num_rows_matched: u64,
    pub num_batches: u64,
    pub total_nanos: u64,
    pub open_nanos: u64,
    pub table_nanos: u64,
    pub filter_nanos: u64,
    pub column_nanos: u64,
    pub aggregation_nanos: u64,
    pub num_schemas_counted: u64,
    pub num_values_viewed: u64,
    pub num_values_copied: u64,
    pub num_table_bytes_decompressed: u64,
    pub num_table_bytes_read: u64,
}

/// The loaded and initialized library. It stays loaded until the process ends.
#[derive(Debug)]
pub struct VeloxLibrary {
    aggregate_archive: AggregateArchiveFunction,
    max_free_memory: u64,
}

impl VeloxLibrary {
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
    /// The file at `path` must be a library that implements `clp_velox.h` in the version that its
    /// `clp_velox_abi_version` returns, or that lacks some of the functions.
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
        // Its dependencies don't survive being unloaded.
        let library: &'static Library = Box::leak(Box::new(library));

        // SAFETY: the function has this type in every version of the interface.
        let abi_version: AbiVersionFunction =
            unsafe { resolve(library, c"clp_velox_abi_version") }?;
        // SAFETY: the function can be called at any time.
        let actual = unsafe { abi_version() };
        if ABI_VERSION != actual {
            return Err(LoadError::AbiVersion { actual });
        }

        // SAFETY: the function has this type in this version of the interface.
        let build_info: BuildInfoFunction = unsafe { resolve(library, c"clp_velox_build_info") }?;
        // SAFETY: as above.
        let init: InitFunction = unsafe { resolve(library, c"clp_velox_init") }?;
        // SAFETY: as above.
        let aggregate_archive: AggregateArchiveFunction =
            unsafe { resolve(library, c"clp_velox_aggregate_archive") }?;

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
            "Loaded the Velox library."
        );
        Ok(Self {
            aggregate_archive,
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

    /// Aggregates the events of an archive that match the query.
    ///
    /// # Returns
    ///
    /// The archive's aggregates on success.
    ///
    /// # Errors
    ///
    /// ## Forwarded from calls
    ///
    /// * [`call`]'s errors.
    /// * [`AggregateValue::try_from`]'s errors.
    /// * [`Aggregate::check_value`]'s errors, as [`AggregateError::InvalidValue`].
    ///
    /// # Panics
    ///
    /// Panics if the index of a column doesn't fit in an [`i32`] (should be unreachable).
    ///
    /// [`Aggregate::check_value`]:
    ///     clp_rust_utils::task_io::query::aggregation::Aggregate::check_value
    pub fn aggregate_archive(
        &self,
        request: &ArchiveRequest,
    ) -> Result<ArchiveAggregates, AggregateError> {
        let search = request.query.query();
        let mut columns: Vec<&AggregateColumn> = Vec::new();
        let mut raw_aggregates = Vec::with_capacity(request.query.aggregates().len());
        for aggregate in request.query.aggregates() {
            let column = aggregate.column().map_or(ALL_ROWS, |column| -> i32 {
                let index = columns
                    .iter()
                    .position(|known| *known == column)
                    .unwrap_or_else(|| -> usize {
                        columns.push(column);
                        columns.len() - 1
                    });
                i32::try_from(index).expect("a query has few aggregates")
            });
            raw_aggregates.push(RawAggregate {
                function: function_code(aggregate.function()),
                column,
            });
        }
        let raw_columns: Vec<_> = columns.into_iter().map(RawColumn::from).collect();

        let begin_millisecs = search.time_range.begin_timestamp_millisecs();
        let end_millisecs = search.time_range.end_timestamp_millisecs();
        let mut flags = 0;
        for (is_set, flag) in [
            (begin_millisecs.is_some(), FLAG_HAS_BEGIN),
            (end_millisecs.is_some(), FLAG_HAS_END),
            (search.ignore_case, FLAG_IGNORE_CASE),
            (
                RowFilter::ClpS == request.query.row_filter(),
                FLAG_FILTER_ROWS_IN_CLP_S,
            ),
        ] {
            if is_set {
                flags |= flag;
            }
        }
        let raw_request = RawRequest {
            archive: RawArchive {
                source: SOURCE_FILESYSTEM,
                reserved: 0,
                location: RawString::from(request.location),
                archive_id: RawString::from(request.archive_id),
            },
            query: RawString::from(search.query_string.as_str()),
            begin_millisecs: begin_millisecs.unwrap_or(0),
            end_millisecs: end_millisecs.unwrap_or(0),
            flags,
            batch_rows: DEFAULT_BATCH_ROWS,
            columns: raw_columns.as_ptr(),
            num_columns: raw_len(raw_columns.len()),
            aggregates: raw_aggregates.as_ptr(),
            num_aggregates: raw_len(raw_aggregates.len()),
        };

        // A value that the library forgets to set must not look like a NULL.
        let unset_value = RawValue {
            kind: VALUE_KIND_UNSET,
            reserved: 0,
            int64_value: 0,
            float64_value: 0.0,
        };
        let mut raw_values = vec![unset_value; raw_aggregates.len()];
        let mut stats = ArchiveStats::default();
        call(|error| -> i32 {
            // SAFETY: all pointers are valid during the call, including those in the request, and
            // `raw_values` has as many values as the request has aggregates.
            unsafe {
                (self.aggregate_archive)(
                    &raw const raw_request,
                    raw_values.as_mut_ptr(),
                    raw_len(raw_values.len()),
                    &raw mut stats,
                    error,
                )
            }
        })?;

        let values = request
            .query
            .aggregates()
            .iter()
            .zip(raw_values)
            .map(|(aggregate, value)| {
                aggregate
                    .check_value(AggregateValue::try_from(value)?)
                    .map_err(AggregateError::InvalidValue)
            })
            .collect::<Result<_, AggregateError>>()?;
        Ok(ArchiveAggregates { values, stats })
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
/// * [`VeloxLibrary::load`]'s errors.
pub fn library(max_free_memory: u64) -> Result<&'static VeloxLibrary, &'static LoadError> {
    static LIBRARY: OnceLock<Result<VeloxLibrary, LoadError>> = OnceLock::new();

    // yscope-linter: allow(errors-doc): the cell holds `VeloxLibrary::load`'s result.
    LIBRARY
        .get_or_init(|| {
            // SAFETY: a CLP installation has no other library at this path.
            unsafe {
                VeloxLibrary::load(
                    &clp_home().join("lib").join("libclp_velox.so"),
                    max_free_memory,
                )
            }
        })
        .as_ref()
}

const ABI_VERSION: u32 = 4;
const STATUS_OK: i32 = 0;
const LOG_LEVEL_WARNING: i32 = 1;
const SOURCE_FILESYSTEM: i32 = 0;
const ALL_ROWS: i32 = -1;
const DEFAULT_BATCH_ROWS: u32 = 0;
const FLAG_HAS_BEGIN: u32 = 1;
const FLAG_HAS_END: u32 = 2;
const FLAG_IGNORE_CASE: u32 = 4;
const FLAG_FILTER_ROWS_IN_CLP_S: u32 = 8;
const VALUE_KIND_UNSET: i32 = -1;

const _: () = {
    assert!(16 == size_of::<RawString>());
    assert!(24 == size_of::<RawError>());
    assert!(16 == size_of::<RawInitOptions>() && 8 == offset_of!(RawInitOptions, max_free_memory));
    assert!(40 == size_of::<RawArchive>());
    assert!(24 == size_of::<RawColumn>());
    assert!(8 == size_of::<RawAggregate>() && 4 == align_of::<RawAggregate>());
    assert!(112 == size_of::<RawRequest>());
    assert!(24 == size_of::<RawValue>());
    assert!(128 == size_of::<ArchiveStats>());

    assert!(0 == offset_of!(RawRequest, archive));
    assert!(40 == offset_of!(RawRequest, query));
    assert!(56 == offset_of!(RawRequest, begin_millisecs));
    assert!(64 == offset_of!(RawRequest, end_millisecs));
    assert!(72 == offset_of!(RawRequest, flags));
    assert!(76 == offset_of!(RawRequest, batch_rows));
    assert!(80 == offset_of!(RawRequest, columns));
    assert!(88 == offset_of!(RawRequest, num_columns));
    assert!(96 == offset_of!(RawRequest, aggregates));
    assert!(104 == offset_of!(RawRequest, num_aggregates));
};

type AbiVersionFunction = unsafe extern "C" fn() -> u32;
type BuildInfoFunction = unsafe extern "C" fn() -> RawString<'static>;
type InitFunction = unsafe extern "C" fn(*const RawInitOptions, *mut RawError) -> i32;
type AggregateArchiveFunction = unsafe extern "C" fn(
    *const RawRequest<'_>,
    *mut RawValue,
    u64,
    *mut ArchiveStats,
    *mut RawError,
) -> i32;

/// Mirror of `clp_velox_string`.
///
/// # Type Parameters
///
/// * `'data` - The lifetime of the string's bytes.
#[derive(Clone, Copy)]
#[repr(C)]
pub struct RawString<'data> {
    data: *const c_char,
    size: u64,
    _data: PhantomData<&'data str>,
}

impl RawString<'_> {
    /// # Returns
    ///
    /// The string, with a replacement for each invalid sequence.
    ///
    /// # Panics
    ///
    /// Panics if the string is larger than the address space (should be unreachable).
    ///
    /// # Safety
    ///
    /// Unless `size` is 0, `data` must point to `size` bytes that don't change during the call.
    pub unsafe fn to_string_lossy(self) -> String {
        if 0 == self.size {
            return String::new();
        }
        let size = usize::try_from(self.size).expect("the string is in memory");
        // SAFETY: the caller guarantees it.
        let bytes = unsafe { std::slice::from_raw_parts(self.data.cast::<u8>(), size) };
        String::from_utf8_lossy(bytes).into_owned()
    }
}

impl<'data> From<&'data str> for RawString<'data> {
    fn from(value: &'data str) -> Self {
        Self {
            data: value.as_ptr().cast(),
            size: raw_len(value.len()),
            _data: PhantomData,
        }
    }
}

/// Mirror of `clp_velox_error`.
#[repr(C)]
pub struct RawError {
    message: *mut c_char,
    capacity: u64,
    size: u64,
}

/// Mirror of `clp_velox_init_options`.
#[repr(C)]
pub struct RawInitOptions {
    pub log_level: i32,
    pub reserved: i32,
    pub max_free_memory: u64,
}

/// Mirror of `clp_velox_archive`.
///
/// # Type Parameters
///
/// * `'request` - The lifetime of the strings.
#[repr(C)]
struct RawArchive<'request> {
    source: i32,
    reserved: i32,
    location: RawString<'request>,
    archive_id: RawString<'request>,
}

/// Mirror of `clp_velox_column`.
///
/// # Type Parameters
///
/// * `'request` - The lifetime of the path.
#[repr(C)]
pub struct RawColumn<'request> {
    path: RawString<'request>,
    column_type: i32,
    reserved: i32,
}

impl RawColumn<'_> {
    /// # Returns
    ///
    /// The constant of the interface for the column's type.
    pub const fn column_type(&self) -> i32 {
        self.column_type
    }
}

impl<'request> RawColumn<'request> {
    /// Factory function.
    ///
    /// # Returns
    ///
    /// The column at `path` with a type that is a constant of the interface.
    pub fn new(path: &'request str, column_type: i32) -> Self {
        Self {
            path: RawString::from(path),
            column_type,
            reserved: 0,
        }
    }
}

impl<'request> From<&'request AggregateColumn> for RawColumn<'request> {
    fn from(column: &'request AggregateColumn) -> Self {
        Self {
            path: RawString::from(column.path.as_str()),
            column_type: match column.column_type {
                AggregateColumnType::Bigint => 0,
                AggregateColumnType::Double => 1,
                AggregateColumnType::Timestamp => 2,
            },
            reserved: 0,
        }
    }
}

/// Mirror of `clp_velox_aggregate`.
#[repr(C)]
struct RawAggregate {
    function: i32,
    column: i32,
}

/// Mirror of `clp_velox_request`.
///
/// # Type Parameters
///
/// * `'request` - The lifetime of the strings.
#[repr(C)]
struct RawRequest<'request> {
    archive: RawArchive<'request>,
    query: RawString<'request>,
    begin_millisecs: i64,
    end_millisecs: i64,
    flags: u32,
    batch_rows: u32,
    columns: *const RawColumn<'request>,
    num_columns: u64,
    aggregates: *const RawAggregate,
    num_aggregates: u64,
}

/// Mirror of `clp_velox_value`.
#[derive(Clone, Copy)]
#[repr(C)]
struct RawValue {
    kind: i32,
    reserved: i32,
    int64_value: i64,
    float64_value: f64,
}

impl TryFrom<RawValue> for AggregateValue {
    type Error = AggregateError;

    fn try_from(value: RawValue) -> Result<Self, Self::Error> {
        match value.kind {
            0 => Ok(Self::Null),
            1 => Ok(Self::Int64(value.int64_value)),
            2 => Ok(Self::Float64(value.float64_value)),
            kind => Err(AggregateError::UnknownValueKind { kind }),
        }
    }
}

/// # Returns
///
/// The constant of the interface for `function`.
const fn function_code(function: AggregateFunction) -> i32 {
    match function {
        AggregateFunction::Count => 0,
        AggregateFunction::Sum => 1,
        AggregateFunction::Min => 2,
        AggregateFunction::Max => 3,
    }
}

/// # Returns
///
/// A length as the interface has it.
///
/// # Panics
///
/// Panics if `len` doesn't fit in a [`u64`] (should be unreachable).
pub fn raw_len(len: usize) -> u64 {
    u64::try_from(len).expect("a length has at most 64 bits")
}

/// Calls a function of the library with a buffer for its error message.
///
/// # Type Parameters
///
/// * `FunctionType` - The type of the function, which returns a status.
///
/// # Errors
///
/// ## Returned directly
///
/// * [`CallError`] if the status isn't [`STATUS_OK`].
pub fn call<FunctionType: FnOnce(*mut RawError) -> i32>(
    function: FunctionType,
) -> Result<(), CallError> {
    const MESSAGE_CAPACITY: usize = 4096;

    let mut message = vec![0_u8; MESSAGE_CAPACITY];
    let mut error = RawError {
        message: message.as_mut_ptr().cast(),
        capacity: raw_len(MESSAGE_CAPACITY),
        size: 0,
    };
    let status = function(&raw mut error);
    if STATUS_OK == status {
        return Ok(());
    }
    message.truncate(usize::try_from(error.size).unwrap_or(MESSAGE_CAPACITY));
    Err(CallError {
        status: Status::from(status),
        message: String::from_utf8_lossy(&message).into_owned(),
    })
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

/// Checks that the CPU has the features that the library is compiled for. Its initializers already
/// use them, so a missing one would end the process.
///
/// # Errors
///
/// ## Forwarded from calls
///
/// * [`check_cpu_features`]'s errors.
#[cfg(target_arch = "x86_64")]
fn check_cpu() -> Result<(), LoadError> {
    check_cpu_features(&cpu_features())
}

/// # Returns
///
/// The CPU features that the library is compiled for, and whether the CPU has them.
#[cfg(target_arch = "x86_64")]
pub fn cpu_features() -> [(&'static str, bool); 6] {
    use std::arch::x86_64::__cpuid;
    use std::arch::x86_64::__cpuid_count;
    use std::arch::x86_64::_xgetbv;

    const EXTENDED: u32 = 0x8000_0000;
    const AVX_STATE: u64 = 0b110;

    let has_bit = |register: u32, bit: u32| 0 != register & (1 << bit);
    let basic = __cpuid(1).ecx;
    let extended = if 7 <= __cpuid(0).eax {
        __cpuid_count(7, 0).ebx
    } else {
        0
    };
    let extra = if EXTENDED < __cpuid(EXTENDED).eax {
        __cpuid(EXTENDED + 1).ecx
    } else {
        0
    };
    // SAFETY: bit 27 says that the instruction can be used.
    let has_avx =
        has_bit(basic, 27) && AVX_STATE == unsafe { _xgetbv(0) } & AVX_STATE && has_bit(basic, 28);
    [
        ("avx", has_avx),
        ("avx2", has_avx && has_bit(extended, 5)),
        ("bmi2", has_bit(extended, 8)),
        ("f16c", has_avx && has_bit(basic, 29)),
        ("fma", has_avx && has_bit(basic, 12)),
        ("lzcnt", has_bit(extra, 5)),
    ]
}

/// # Errors
///
/// ## Returned directly
///
/// * [`LoadError::UnsupportedArchitecture`] always, since the library is only built for x86-64.
#[cfg(not(target_arch = "x86_64"))]
const fn check_cpu() -> Result<(), LoadError> {
    Err(LoadError::UnsupportedArchitecture)
}

/// # Errors
///
/// ## Returned directly
///
/// * [`LoadError::MissingCpuFeature`] if one of `features`, pairs of a name and whether the CPU has
///   the feature, is missing.
#[cfg(target_arch = "x86_64")]
fn check_cpu_features(features: &[(&'static str, bool)]) -> Result<(), LoadError> {
    features
        .iter()
        .find(|(_, is_supported)| !is_supported)
        .map_or(Ok(()), |(feature, _)| {
            Err(LoadError::MissingCpuFeature { feature })
        })
}

#[cfg(all(test, target_arch = "x86_64"))]
mod tests {
    use std::path::Path;

    use anyhow::Context;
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
    use clp_rust_utils::task_io::query::aggregation::RowFilter;
    use clp_rust_utils::types::non_empty_string::ExpectedNonEmpty;
    use non_empty_string::NonEmptyString;

    use super::AggregateError;
    use super::ArchiveAggregates;
    use super::ArchiveRequest;
    use super::ArchiveStats;
    use super::LoadError;
    use super::Status;
    use super::VeloxLibrary;
    use super::check_cpu_features;
    use super::cpu_features;
    use crate::test_utils::build_velox_stub;

    const MAX_FREE_MEMORY: u64 = 0;

    /// Archives for a stand-in for the library.
    struct Archives {
        directory: tempfile::TempDir,
        library: VeloxLibrary,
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
        /// * [`build_velox_stub`]'s errors.
        /// * [`VeloxLibrary::load`]'s errors.
        fn new() -> anyhow::Result<Self> {
            let directory = tempfile::tempdir()?;
            let path = build_velox_stub(directory.path(), "clp_velox", &[])?;
            // SAFETY: the stand-in implements the interface.
            let library = unsafe { VeloxLibrary::load(&path, MAX_FREE_MEMORY) }?;
            Ok(Self { directory, library })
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
        /// * [`std::fs::write`]'s errors.
        /// * [`VeloxLibrary::aggregate_archive`]'s errors.
        fn aggregate(
            &self,
            content: &str,
            query: &AggregationQuery,
        ) -> anyhow::Result<ArchiveAggregates> {
            let location = self.directory.path().join("archive");
            std::fs::write(&location, content)?;
            Ok(self.library.aggregate_archive(&ArchiveRequest {
                location: location.to_str().expect("the path is valid Unicode"),
                archive_id: "the-id",
                query,
            })?)
        }

        /// Aggregates an archive that has `content`, which must fail.
        ///
        /// # Returns
        ///
        /// The error of the library on success.
        ///
        /// # Errors
        ///
        /// ## Forwarded from calls
        ///
        /// * [`anyhow::Error::downcast`]'s errors.
        ///
        /// # Panics
        ///
        /// Panics if the archive can be aggregated.
        fn error(&self, content: &str, query: &AggregationQuery) -> anyhow::Result<AggregateError> {
            self.aggregate(content, query)
                .expect_err("the library must fail")
                .downcast()
        }
    }

    #[test]
    fn values_and_statistics_of_the_library_are_returned_in_order() -> anyhow::Result<()> {
        let archives = Archives::new()?;
        let query = aggregation(vec![
            Aggregate::CountAll,
            Aggregate::Sum(column("a", AggregateColumnType::Bigint)),
            Aggregate::Min(column("b", AggregateColumnType::Double)),
            Aggregate::Max(column("b", AggregateColumnType::Double)),
        ])?;
        assert_eq!(
            archives.aggregate("values int64 7 null float64 -inf float64 0.1", &query)?,
            ArchiveAggregates {
                values: vec![
                    AggregateValue::Int64(7),
                    AggregateValue::Null,
                    AggregateValue::Float64(f64::NEG_INFINITY),
                    AggregateValue::Float64(0.1),
                ],
                stats: ArchiveStats {
                    num_schemas_matched: 1,
                    num_schemas_scanned: 2,
                    num_rows_scanned: 3,
                    num_rows_matched: 4,
                    num_batches: 5,
                    total_nanos: 6,
                    open_nanos: 7,
                    table_nanos: 8,
                    filter_nanos: 9,
                    column_nanos: 10,
                    aggregation_nanos: 11,
                    num_schemas_counted: 12,
                    num_values_viewed: 13,
                    num_values_copied: 14,
                    num_table_bytes_decompressed: 15,
                    num_table_bytes_read: 16,
                },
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
        )?
        .with_engine(AggregationEngine::Velox, RowFilter::ClpS)?;
        assert_eq!(
            archives.error("echo", &query)?.to_string(),
            "INTERNAL: source=FILESYSTEM id=the-id query=a: \"\u{e9}\" begin=-5 end=6 \
             flags=HAS_BEGIN,HAS_END,IGNORE_CASE,FILTER_ROWS_IN_CLP_S, batch_rows=DEFAULT \
             column=a:INT64 column=a:FLOAT64 column=t.$date:TIMESTAMP aggregate=COUNT:0 \
             aggregate=COUNT:ALL_ROWS aggregate=SUM:1 aggregate=MIN:2 aggregate=MAX:0"
        );

        for (time_range, expected) in [
            (TimeRange::new(None, None)?, "begin=0 end=0 flags= "),
            (
                TimeRange::new(Some(0), None)?,
                "begin=0 end=0 flags=HAS_BEGIN, ",
            ),
            (
                TimeRange::new(None, Some(9))?,
                "begin=0 end=9 flags=HAS_END, ",
            ),
        ] {
            let query = AggregationQuery::new(
                SearchQuery {
                    time_range,
                    ..search_query()
                },
                vec![Aggregate::CountAll],
            )?;
            let message = archives.error("echo", &query)?.to_string();
            assert!(message.contains(expected), "{message}");
        }
        Ok(())
    }

    #[test]
    fn every_status_but_ok_is_an_error_with_the_message() -> anyhow::Result<()> {
        let archives = Archives::new()?;
        let query = aggregation(vec![Aggregate::CountAll])?;
        for (name, status, expected_name) in [
            (
                "INVALID_ARGUMENT",
                Status::InvalidArgument,
                "INVALID_ARGUMENT",
            ),
            ("INVALID_QUERY", Status::InvalidQuery, "INVALID_QUERY"),
            ("UNSUPPORTED", Status::Unsupported, "UNSUPPORTED"),
            ("ARCHIVE_READ", Status::ArchiveRead, "ARCHIVE_READ"),
            (
                "NUMERIC_OVERFLOW",
                Status::NumericOverflow,
                "NUMERIC_OVERFLOW",
            ),
            ("OUT_OF_MEMORY", Status::OutOfMemory, "OUT_OF_MEMORY"),
            ("INTERNAL", Status::Internal, "INTERNAL"),
            ("NOT_INITIALIZED", Status::NotInitialized, "NOT_INITIALIZED"),
            ("9", Status::Unknown(9), "unknown status 9"),
            ("-1", Status::Unknown(-1), "unknown status -1"),
        ] {
            let error = archives.error(&format!("status {name} the r\u{e9}ason"), &query)?;
            assert_eq!(
                error.to_string(),
                format!("{expected_name}: the r\u{e9}ason")
            );
            let AggregateError::Call(error) = error else {
                anyhow::bail!("expected a failed call, got {error:?}");
            };
            assert_eq!(error.status, status);
        }
        Ok(())
    }

    #[test]
    fn message_is_never_longer_than_its_buffer() -> anyhow::Result<()> {
        let archives = Archives::new()?;
        let query = aggregation(vec![Aggregate::CountAll])?;
        for (claimed_size, expected_size) in [(0, 0), (4096, 4096), (4097, 4096), (u64::MAX, 4096)]
        {
            let AggregateError::Call(error) =
                archives.error(&format!("message {claimed_size}"), &query)?
            else {
                anyhow::bail!("expected a failed call");
            };
            assert_eq!(error.message, "x".repeat(expected_size));
        }
        Ok(())
    }

    #[test]
    fn values_that_the_interface_excludes_are_errors() -> anyhow::Result<()> {
        let archives = Archives::new()?;
        let count = aggregation(vec![Aggregate::CountAll])?;
        let integer_sum = aggregation(vec![Aggregate::Sum(column(
            "a",
            AggregateColumnType::Bigint,
        ))])?;
        let float_sum = aggregation(vec![Aggregate::Sum(column(
            "a",
            AggregateColumnType::Double,
        ))])?;
        for (query, value) in [
            (&count, "null"),
            (&count, "float64 1"),
            (&integer_sum, "float64 1"),
            (&float_sum, "int64 1"),
        ] {
            let error = archives.error(&format!("values {value}"), query)?;
            let AggregateError::InvalidValue(cause) = &error else {
                anyhow::bail!("expected an invalid value, got {error:?}");
            };
            assert_eq!(
                error.to_string(),
                format!("the Velox library returned an invalid value: {cause}")
            );
        }
        for (value, expected_kind) in [("kind 3", 3), ("unset", -1)] {
            let error = archives.error(&format!("values {value}"), &integer_sum)?;
            assert!(
                matches!(error, AggregateError::UnknownValueKind { kind } if expected_kind == kind),
                "{error:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn library_that_cannot_be_used_is_an_error() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let load = |path: &Path| {
            // SAFETY: every file that the test creates implements the interface, except for what
            // `VeloxLibrary::load` checks.
            unsafe { VeloxLibrary::load(path, MAX_FREE_MEMORY) }
                .expect_err("the library can't be used")
        };

        let path = directory.path().join("missing.so");
        assert_eq!(
            load(&path).to_string(),
            format!(
                "this worker was built without Velox: `{}` not found",
                path.display()
            )
        );

        let path = directory.path().join("text.so");
        std::fs::write(&path, "text")?;
        let error = load(&path);
        let LoadError::Open(cause) = &error else {
            anyhow::bail!("expected a file that can't be opened, got {error:?}");
        };
        assert_eq!(
            error.to_string(),
            format!("failed to load the Velox library: {cause}")
        );

        let path = build_velox_stub(directory.path(), "version", &["-DSTUB_ABI_VERSION=1"])?;
        assert!(matches!(load(&path), LoadError::AbiVersion { actual: 1 }));

        let path = build_velox_stub(
            directory.path(),
            "incomplete",
            &["-DSTUB_WITHOUT_BUILD_INFO"],
        )?;
        assert!(matches!(load(&path), LoadError::Open(_)));

        let path = build_velox_stub(directory.path(), "memory", &["-DSTUB_MAX_FREE_MEMORY=1"])?;
        assert!(matches!(load(&path), LoadError::Init(_)));

        let path = build_velox_stub(directory.path(), "init", &["-DSTUB_INIT_STATUS=7"])?;
        assert_eq!(
            load(&path).to_string(),
            "failed to initialize the Velox library: INTERNAL: the stub can't be initialized"
        );
        Ok(())
    }

    #[test]
    fn cpu_features_are_those_of_the_system() -> anyhow::Result<()> {
        let info = std::fs::read_to_string("/proc/cpuinfo")?;
        let flags: Vec<_> = info
            .lines()
            .find(|line| line.starts_with("flags"))
            .context("the system lists no flags")?
            .split_whitespace()
            .collect();
        for (feature, is_supported) in cpu_features() {
            let flag = if "lzcnt" == feature { "abm" } else { feature };
            assert_eq!(is_supported, flags.contains(&flag), "{feature}");
        }
        Ok(())
    }

    #[test]
    fn missing_cpu_feature_is_named() {
        let features = cpu_features().map(|(feature, _)| feature);
        check_cpu_features(&features.map(|feature| (feature, true)))
            .expect("the CPU has every feature");
        for missing in features {
            let error = check_cpu_features(&features.map(|feature| (feature, feature != missing)))
                .expect_err("the CPU lacks a feature");
            assert!(
                matches!(error, LoadError::MissingCpuFeature { feature } if missing == feature),
                "{error:?}"
            );
        }
    }

    #[test]
    fn checked_cpu_features_are_those_that_the_library_is_compiled_for() -> anyhow::Result<()> {
        let script = std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../clp-velox/deps/env.sh"),
        )?;
        let flags = script
            .lines()
            .find_map(|line| line.strip_prefix("export CPU_FLAGS=\"")?.strip_suffix('"'))
            .context("the script has no flags for the CPU")?;
        let mut compiled_for = flags
            .split_whitespace()
            .map(|flag| {
                flag.strip_prefix("-m")
                    .with_context(|| format!("`{flag}` isn't a feature"))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        compiled_for.sort_unstable();
        assert_eq!(cpu_features().map(|(feature, _)| feature)[..], compiled_for);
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
    /// The aggregates over every event of the default dataset on success.
    ///
    /// # Errors
    ///
    /// ## Forwarded from calls
    ///
    /// * [`AggregationQuery::new`]'s errors.
    fn aggregation(aggregates: Vec<Aggregate>) -> anyhow::Result<AggregationQuery> {
        Ok(AggregationQuery::new(search_query(), aggregates)?)
    }
}
