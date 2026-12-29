//! The executable that aggregates the archives of a dataset and prints the result as JSON.

use std::io::BufRead;
use std::io::Write;
use std::num::NonZeroU64;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::Context;
use clap::CommandFactory;
use clap::Parser;
use clap::error::ErrorKind;
use clp_rust_utils::clp_config::package::config::Config;
use clp_rust_utils::clp_config::package::credentials;
use clp_rust_utils::dataset::DatasetName;
use clp_rust_utils::job_config::TimeRange;
use clp_rust_utils::serde::yaml;
use clp_rust_utils::task_io::query::aggregation::Aggregate;
use clp_rust_utils::task_io::query::aggregation::AggregateColumnType;
use clp_rust_utils::task_io::query::aggregation::AggregateFunction;
use clp_rust_utils::task_io::query::aggregation::AggregateValue;
use clp_rust_utils::task_io::query::aggregation::AggregationEngine;
use clp_rust_utils::task_io::query::aggregation::MAX_NUM_AGGREGATES;
use clp_rust_utils::task_io::query::aggregation::RowFilter;
use clp_rust_utils::task_io::query::grouping::MapMerge;
use clp_rust_utils::types::non_empty_string::ExpectedNonEmpty;
use non_empty_string::NonEmptyString;
use query_coordinator::job_handle::aggregation::AggregateResult;
use query_coordinator::job_handle::aggregation::AggregateSpec;
use query_coordinator::job_handle::aggregation::AggregationReport;
use query_coordinator::job_handle::aggregation::AggregationRequest;
use query_coordinator::job_handle::aggregation::AggregationRunner;
use query_coordinator::job_handle::aggregation::Error;
use query_coordinator::job_handle::aggregation::Output;
use query_coordinator::job_handle::aggregation::Request;
use query_coordinator::job_handle::group_table::GroupColumn;
use query_coordinator::job_handle::group_table::GroupValue;
use query_coordinator::job_handle::grouping::GroupRequest;
use query_coordinator::job_handle::grouping::RawGroups;
use query_coordinator::raw_clock::RawInstant;
use serde::Deserialize;
use serde::Serialize;
use tokio::signal::unix::SignalKind;
use tokio::signal::unix::signal;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// The version of the output's format.
const FORMAT: u32 = 1;

/// Command-line arguments of the client.
#[derive(Debug, Parser)]
#[command(
    name = "clp-aggregate",
    version,
    about = "Aggregate the archives of a dataset and print the result as one line of JSON."
)]
struct Cli {
    /// Path to the configuration file.
    #[arg(short, long, value_name = "PATH")]
    config: PathBuf,

    /// The dataset to aggregate.
    #[arg(long, value_name = "NAME")]
    dataset: DatasetName,

    /// An aggregate: `count(*)`, or `count`, `sum`, `min` or `max` of a column, as in `sum(a.b)`.
    /// The column's type can follow, as in `sum(a.b:bigint)`: `bigint`, `double` or `timestamp`.
    /// Can be repeated.
    #[arg(
        long = "aggregate",
        value_name = "AGGREGATE",
        required_unless_present = "stdin"
    )]
    aggregates: Vec<AggregateSpec>,

    /// The KQL query that selects the events.
    #[arg(long, value_name = "KQL", default_value = "*")]
    query: NonEmptyString,

    /// The first timestamp of the events, in epoch milliseconds.
    #[arg(long, value_name = "MILLISECS", allow_negative_numbers = true)]
    begin_ts: Option<i64>,

    /// The last timestamp of the events, in epoch milliseconds.
    #[arg(long, value_name = "MILLISECS", allow_negative_numbers = true)]
    end_ts: Option<i64>,

    /// Ignore the case of the query's strings.
    #[arg(long)]
    ignore_case: bool,

    /// What aggregates the archives: `velox`, `datafusion` or `loop`.
    #[arg(long, value_name = "ENGINE", default_value_t)]
    engine: AggregationEngine,

    /// What filters the rows: `velox`, which stands for the engine, or `clp-s` for comparison.
    #[arg(long, value_name = "FILTER", default_value_t)]
    row_filter: RowFilter,

    /// The delay between two polls of the job's state.
    #[arg(long, value_name = "MILLISECS", default_value = "20")]
    poll_interval_ms: NonZeroU64,

    /// How long an aggregation may take before it's cancelled.
    #[arg(long, value_name = "SECS")]
    timeout_secs: Option<NonZeroU64>,

    /// Read aggregations from stdin, one JSON object per line, and answer each with one line.
    #[arg(
        long,
        conflicts_with_all = [
            "aggregates",
            "query",
            "begin_ts",
            "end_ts",
            "ignore_case",
            "engine",
            "row_filter",
        ]
    )]
    stdin: bool,
}

impl Cli {
    /// # Returns
    ///
    /// The aggregation that the arguments describe, or [`None`] if stdin has the aggregations, on
    /// success.
    ///
    /// # Errors
    ///
    /// ## Forwarded from calls
    ///
    /// * [`check_num_aggregates`]'s errors.
    /// * [`TimeRange::new`]'s errors.
    fn aggregation(&self) -> anyhow::Result<Option<AggregationRequest>> {
        if self.stdin {
            return Ok(None);
        }
        check_num_aggregates(self.aggregates.len())?;
        Ok(Some(AggregationRequest {
            dataset: self.dataset.clone(),
            aggregates: self.aggregates.clone(),
            query_string: self.query.clone(),
            time_range: TimeRange::new(self.begin_ts, self.end_ts)?,
            ignore_case: self.ignore_case,
            engine: self.engine,
            row_filter: self.row_filter,
            timeout_secs: self.timeout_secs,
        }))
    }

    /// Loads the configuration and connects to the CLP database and to Spider.
    ///
    /// # Returns
    ///
    /// The runner for aggregations on success.
    ///
    /// # Errors
    ///
    /// ## Forwarded from calls
    ///
    /// * [`yaml::from_path`]'s errors.
    /// * [`credentials::Database::from_env`]'s errors.
    /// * [`AggregationRunner::connect`]'s errors.
    async fn connect(&self) -> anyhow::Result<AggregationRunner> {
        let config: Config =
            yaml::from_path(&self.config).context("failed to load the configuration file")?;
        let database_credentials = credentials::Database::from_env()
            .context("failed to read the credentials of the CLP database")?;
        Ok(AggregationRunner::connect(
            &config,
            &database_credentials,
            Duration::from_millis(self.poll_interval_ms.get()),
        )
        .await?)
    }
}

/// An aggregation on a line of stdin.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct StdinRequest {
    aggregates: Vec<String>,

    #[serde(default)]
    group_by: Vec<String>,

    #[serde(default)]
    order_by: Option<String>,

    #[serde(default)]
    limit: Option<NonZeroU64>,

    #[serde(default)]
    query: Option<NonEmptyString>,

    #[serde(default)]
    begin_ts: Option<i64>,

    #[serde(default)]
    end_ts: Option<i64>,

    #[serde(default)]
    ignore_case: bool,

    #[serde(default)]
    engine: Option<AggregationEngine>,

    #[serde(default)]
    row_filter: RowFilter,

    #[serde(default)]
    result: Option<ResultField>,

    #[serde(default)]
    merge: Option<MergeField>,

    #[serde(default)]
    timeout_secs: Option<NonZeroU64>,
}

/// What the job of a request with groups leaves behind.
#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ResultField {
    AllPairs,
}

/// What combines the groups of the archives.
#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum MergeField {
    Direct,
}

impl StdinRequest {
    /// # Returns
    ///
    /// The aggregation on success.
    ///
    /// # Errors
    ///
    /// ## Returned directly
    ///
    /// * [`anyhow::Error`] if the request has fields that only make sense with groups or without
    ///   them, but not the other way around, or a result although no aggregator combines the
    ///   groups.
    ///
    /// ## Forwarded from calls
    ///
    /// * [`check_num_aggregates`]'s errors.
    /// * [`RawGroups::parse`]'s errors.
    /// * [`str::parse`]'s errors.
    /// * [`TimeRange::new`]'s errors.
    fn into_aggregation(self, options: &ServeOptions) -> anyhow::Result<Request> {
        check_num_aggregates(self.aggregates.len())?;
        let groups = RawGroups {
            group_by: &self.group_by,
            aggregates: &self.aggregates,
            order_by: self.order_by.as_deref(),
        };
        let query_string = self
            .query
            .unwrap_or_else(|| NonEmptyString::from_static_str("*"));
        let time_range = TimeRange::new(self.begin_ts, self.end_ts)?;
        let timeout_secs = self.timeout_secs.or(options.timeout_secs);
        if groups.is_grouping() {
            anyhow::ensure!(
                RowFilter::default() == self.row_filter,
                "a query with groups can't have another row filter"
            );
            return Ok(Request::Groups(GroupRequest {
                dataset: options.answer.dataset.clone(),
                groups: groups.parse()?,
                limit: self.limit,
                query_string,
                time_range,
                ignore_case: self.ignore_case,
                engine: self.engine.unwrap_or(AggregationEngine::DataFusion),
                merge: match (self.merge, self.result) {
                    (None, None) => MapMerge::Aggregators,
                    (None, Some(ResultField::AllPairs)) => MapMerge::AggregatorsOfAllPairs,
                    (Some(MergeField::Direct), None) => MapMerge::Table,
                    (Some(MergeField::Direct), Some(_)) => {
                        anyhow::bail!("only aggregators can leave behind a result")
                    }
                },
                timeout_secs,
            }));
        }
        anyhow::ensure!(
            self.order_by.is_none()
                && self.limit.is_none()
                && self.result.is_none()
                && self.merge.is_none(),
            "only a query with groups can have an order, a limit, a result or a merge"
        );
        Ok(Request::Values(AggregationRequest {
            dataset: options.answer.dataset.clone(),
            aggregates: self
                .aggregates
                .iter()
                .map(|aggregate| aggregate.parse())
                .collect::<Result<_, _>>()?,
            query_string,
            time_range,
            ignore_case: self.ignore_case,
            engine: self.engine.unwrap_or_default(),
            row_filter: self.row_filter,
            timeout_secs,
        }))
    }
}

/// Options for the aggregations from stdin.
struct ServeOptions {
    answer: AnswerOptions,
    timeout_secs: Option<NonZeroU64>,
}

impl ServeOptions {
    /// Runs the aggregations of `lines` one after the other until the input ends or the process is
    /// interrupted, and answers each before it takes the next.
    ///
    /// # Type Parameters
    ///
    /// * `RunType` - The type of the function that runs an aggregation.
    /// * `OutputType` - The type of the output.
    ///
    /// # Returns
    ///
    /// Whether the input ended or the process was interrupted, on success.
    ///
    /// # Errors
    ///
    /// ## Forwarded from calls
    ///
    /// * [`write_line`]'s errors.
    ///
    /// ## Forwarded from values
    ///
    /// * The error of `lines`, if the input can't be read.
    async fn serve<RunType: AsyncFn(Request) -> AggregationReport, OutputType: Write>(
        &self,
        run: RunType,
        mut lines: mpsc::Receiver<std::io::Result<Vec<u8>>>,
        output: &mut OutputType,
        interruption: &CancellationToken,
    ) -> anyhow::Result<Outcome> {
        write_line(
            output,
            &Ready {
                format: FORMAT,
                status: Status::Ready,
            },
        )?;
        loop {
            let line = tokio::select! {
                biased;
                () = interruption.cancelled() => return Ok(Outcome::Interrupted),
                line = lines.recv() => line,
            };
            let Some(line) = line else {
                return Ok(Outcome::Succeeded);
            };
            // yscope-linter: allow(errors-doc-opaque): the error that `lines` had instead of a
            // line.
            let line = line.context("failed to read stdin")?;
            let request = serde_json::from_slice::<StdinRequest>(&line)
                .context("the line isn't a valid aggregation")
                .and_then(|request| request.into_aggregation(self));
            let answer = match request {
                Ok(request) => Answer::from_report(&self.answer, run(request).await),
                Err(error) => Answer::from_error(&self.answer, &error),
            };
            write_line(output, &answer)?;
        }
    }
}

/// What all answers of the process have in common.
struct AnswerOptions {
    dataset: DatasetName,
    poll_interval_ms: NonZeroU64,

    /// How long connecting took, or [`None`] if that failed.
    connect: Option<Duration>,
}

/// The line that tells that the client is connected and reads aggregations from stdin.
#[derive(Debug, Serialize)]
struct Ready {
    format: u32,
    status: Status,
}

/// The line that answers an aggregation.
#[derive(Debug, Serialize)]
struct Answer {
    format: u32,
    status: Status,
    error: Option<String>,
    spider_job_id: Option<String>,
    dataset: DatasetName,
    num_archives: Option<usize>,

    #[serde(skip_serializing_if = "Option::is_none")]
    results: Option<Vec<AnswerResult>>,

    #[serde(skip_serializing_if = "Option::is_none")]
    columns: Option<Vec<GroupColumn>>,

    #[serde(skip_serializing_if = "Option::is_none")]
    rows: Option<Vec<Vec<GroupValue>>>,

    times_us: AnswerTimes,
    poll_interval_ms: NonZeroU64,
    start_unix_ms: Option<u64>,
    client_version: &'static str,
}

impl Answer {
    /// Factory function.
    ///
    /// # Returns
    ///
    /// The answer for an aggregation that ran.
    fn from_report(options: &AnswerOptions, report: AggregationReport) -> Self {
        let mut results = None;
        let mut columns = None;
        let mut rows = None;
        let (status, error) = match report.result {
            Ok(output) => {
                match output {
                    Output::Values(values) => {
                        results = Some(values.into_iter().map(AnswerResult::from).collect());
                    }
                    Output::Groups(table) => {
                        columns = Some(table.columns);
                        rows = Some(table.rows);
                    }
                }
                (Status::Succeeded, None)
            }
            Err(error) => (Status::from(&error), Some(error.to_string())),
        };
        let times = report.times;
        Self {
            format: FORMAT,
            status,
            error,
            spider_job_id: report.spider_job_id.map(|id| id.to_string()),
            dataset: options.dataset.clone(),
            num_archives: report.num_archives,
            results,
            columns,
            rows,
            times_us: AnswerTimes {
                connect: options.connect.map(to_micros),
                resolve: times.resolve.map(to_micros),
                select: times.select.map(to_micros),
                submit: times.submit.map(to_micros),
                run: times.run.map(to_micros),
                read: times.read.map(to_micros),
                query: Some(to_micros(times.total)),
            },
            poll_interval_ms: options.poll_interval_ms,
            start_unix_ms: Some(report.start_unix_millisecs),
            client_version: env!("CARGO_PKG_VERSION"),
        }
    }

    /// Factory function.
    ///
    /// # Returns
    ///
    /// The answer for an aggregation that couldn't even start.
    fn from_error(options: &AnswerOptions, error: &anyhow::Error) -> Self {
        let (status, error) = error.downcast_ref::<Error>().map_or_else(
            // The message of a cause already contains the ones of its own sources.
            || {
                let messages: Vec<_> = error.chain().take(2).map(ToString::to_string).collect();
                (Status::Failed, messages.join(": "))
            },
            |error| (Status::from(error), error.to_string()),
        );
        Self {
            format: FORMAT,
            status,
            error: Some(error),
            spider_job_id: None,
            dataset: options.dataset.clone(),
            num_archives: None,
            results: None,
            columns: None,
            rows: None,
            times_us: AnswerTimes {
                connect: options.connect.map(to_micros),
                ..AnswerTimes::default()
            },
            poll_interval_ms: options.poll_interval_ms,
            start_unix_ms: None,
            client_version: env!("CARGO_PKG_VERSION"),
        }
    }
}

/// An aggregate and its value in an [`Answer`].
#[derive(Debug, Serialize)]
struct AnswerResult {
    function: AggregateFunction,
    column: Option<NonEmptyString>,

    #[serde(skip_serializing_if = "Option::is_none")]
    column_type: Option<AggregateColumnType>,

    r#type: ResultType,

    /// The value as text, so that no JSON reader rounds it, or [`None`] for NULL.
    value: Option<String>,
}

impl From<AggregateResult> for AnswerResult {
    fn from(result: AggregateResult) -> Self {
        let column = result.aggregate.column();
        Self {
            function: result.aggregate.function(),
            column: column.map(|column| column.path.clone()),
            column_type: column.map(|column| column.column_type),
            r#type: ResultType::from(&result.aggregate),
            value: match result.value {
                AggregateValue::Null => None,
                AggregateValue::Int64(value) => Some(value.to_string()),
                AggregateValue::Float64(f64::INFINITY) => Some("Infinity".to_owned()),
                AggregateValue::Float64(f64::NEG_INFINITY) => Some("-Infinity".to_owned()),
                AggregateValue::Float64(value) => Some(format!("{value:?}")),
            },
        }
    }
}

/// How long the steps of an aggregation took, in microseconds. A step that wasn't completed is
/// [`None`].
#[derive(Debug, Default, Serialize)]
struct AnswerTimes {
    connect: Option<u64>,
    resolve: Option<u64>,
    select: Option<u64>,
    submit: Option<u64>,
    run: Option<u64>,
    read: Option<u64>,
    query: Option<u64>,
}

/// The state that a line of the output reports.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Status {
    Ready,
    Succeeded,
    Failed,
    Cancelled,
}

impl From<&Error> for Status {
    fn from(error: &Error) -> Self {
        match error {
            Error::Interrupted => Self::Cancelled,
            Error::JobAbandoned { reason, .. } => Self::from(reason.as_ref()),
            _ => Self::Failed,
        }
    }
}

/// The type of an aggregate's value.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum ResultType {
    Bigint,
    Double,
    TimestampNs,
}

impl From<&Aggregate> for ResultType {
    fn from(aggregate: &Aggregate) -> Self {
        match (aggregate.function(), aggregate.column()) {
            (AggregateFunction::Count, _) | (_, None) => Self::Bigint,
            (_, Some(column)) => match column.column_type {
                AggregateColumnType::Bigint => Self::Bigint,
                AggregateColumnType::Double => Self::Double,
                AggregateColumnType::Timestamp => Self::TimestampNs,
            },
        }
    }
}

/// How the process ends.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Outcome {
    Succeeded,
    Failed,
    Interrupted,
}

impl From<Status> for Outcome {
    fn from(status: Status) -> Self {
        match status {
            Status::Ready | Status::Succeeded => Self::Succeeded,
            Status::Failed => Self::Failed,
            Status::Cancelled => Self::Interrupted,
        }
    }
}

impl From<Outcome> for ExitCode {
    fn from(outcome: Outcome) -> Self {
        Self::from(match outcome {
            Outcome::Succeeded => 0,
            Outcome::Failed => 1,
            Outcome::Interrupted => 130,
        })
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<ExitCode> {
    let args = Cli::parse();
    let request = args.aggregation().unwrap_or_else(|error| {
        Cli::command()
            .error(ErrorKind::ValueValidation, format!("{error:#}"))
            .exit()
    });

    tracing_subscriber::fmt()
        .event_format(
            tracing_subscriber::fmt::format()
                .with_level(true)
                .with_target(false)
                .with_file(true)
                .with_line_number(true)
                .json(),
        )
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_ansi(false)
        .with_writer(std::io::stderr)
        .init();

    let interruption = CancellationToken::new();
    cancel_on_signals(&interruption)?;

    let mut output = std::io::stdout();
    let mut answer_options = AnswerOptions {
        dataset: args.dataset.clone(),
        poll_interval_ms: args.poll_interval_ms,
        connect: None,
    };
    let connect_start = RawInstant::now();
    let connected = tokio::select! {
        connected = args.connect() => connected,
        () = interruption.cancelled() => Err(Error::Interrupted.into()),
    };
    let runner = match connected {
        Ok(runner) => runner,
        Err(error) => {
            let answer = Answer::from_error(&answer_options, &error);
            write_line(&mut output, &answer)?;
            return Ok(Outcome::from(answer.status).into());
        }
    };
    answer_options.connect = Some(connect_start.elapsed());

    let outcome = if let Some(request) = request {
        let report = runner.run(&Request::Values(request), &interruption).await;
        let answer = Answer::from_report(&answer_options, report);
        write_line(&mut output, &answer)?;
        Outcome::from(answer.status)
    } else {
        ServeOptions {
            answer: answer_options,
            timeout_secs: args.timeout_secs,
        }
        .serve(
            async |request| runner.run(&request, &interruption).await,
            read_lines(std::io::stdin()),
            &mut output,
            &interruption,
        )
        .await?
    };
    Ok(outcome.into())
}

/// Cancels `interruption` when the process receives SIGINT or SIGTERM.
///
/// # Errors
///
/// ## Forwarded from calls
///
/// * [`signal`]'s errors.
fn cancel_on_signals(interruption: &CancellationToken) -> anyhow::Result<()> {
    let mut sigint = signal(SignalKind::interrupt()).context("failed to listen for SIGINT")?;
    let mut sigterm = signal(SignalKind::terminate()).context("failed to listen for SIGTERM")?;
    let interruption = interruption.clone();
    tokio::spawn(async move {
        tokio::select! {
            _ = sigint.recv() => {}
            _ = sigterm.recv() => {}
        }
        interruption.cancel();
    });
    Ok(())
}

/// Reads lines on a thread of its own, which doesn't keep the process from ending.
///
/// # Type Parameters
///
/// * `InputType` - The type of the input.
///
/// # Returns
///
/// The lines. The channel closes at the end of the input and after an error.
fn read_lines<InputType: std::io::Read + Send + 'static>(
    input: InputType,
) -> mpsc::Receiver<std::io::Result<Vec<u8>>> {
    let (sender, receiver) = mpsc::channel(1);
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(input).split(b'\n') {
            let is_error = line.is_err();
            if sender.blocking_send(line).is_err() || is_error {
                break;
            }
        }
    });
    receiver
}

/// Writes a value as one line of JSON and flushes the output.
///
/// # Type Parameters
///
/// * `OutputType` - The type of the output.
/// * `ValueType` - The type of the value.
///
/// # Errors
///
/// ## Forwarded from calls
///
/// * [`serde_json::to_vec`]'s errors.
/// * [`Write::write_all`]'s errors.
/// * [`Write::flush`]'s errors.
fn write_line<OutputType: Write, ValueType: Serialize>(
    output: &mut OutputType,
    value: &ValueType,
) -> anyhow::Result<()> {
    let mut line = serde_json::to_vec(value)?;
    line.push(b'\n');
    output.write_all(&line)?;
    output.flush()?;
    Ok(())
}

/// # Errors
///
/// ## Returned directly
///
/// * [`anyhow::Error`] if a query can't have `num_aggregates` aggregates.
fn check_num_aggregates(num_aggregates: usize) -> anyhow::Result<()> {
    anyhow::ensure!(
        (1..=MAX_NUM_AGGREGATES).contains(&num_aggregates),
        "a query has 1 to {MAX_NUM_AGGREGATES} aggregates, not {num_aggregates}"
    );
    Ok(())
}

/// # Returns
///
/// The duration in microseconds.
fn to_micros(duration: Duration) -> u64 {
    u64::try_from(duration.as_micros()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU64;
    use std::process::ExitCode;
    use std::sync::Mutex;
    use std::time::Duration;

    use clap::Parser;
    use clap::error::ErrorKind;
    use clp_rust_utils::dataset::DatasetName;
    use clp_rust_utils::job_config::TimeRange;
    use clp_rust_utils::task_io::query::aggregation::Aggregate;
    use clp_rust_utils::task_io::query::aggregation::AggregateColumn;
    use clp_rust_utils::task_io::query::aggregation::AggregateColumnType;
    use clp_rust_utils::task_io::query::aggregation::AggregateValue;
    use clp_rust_utils::task_io::query::aggregation::AggregationEngine;
    use clp_rust_utils::task_io::query::aggregation::RowFilter;
    use clp_rust_utils::task_io::query::grouping::GroupAggregate;
    use clp_rust_utils::task_io::query::grouping::MapMerge;
    use clp_rust_utils::task_io::query::grouping::OrderBy;
    use clp_rust_utils::types::non_empty_string::ExpectedNonEmpty;
    use non_empty_string::NonEmptyString;
    use query_coordinator::job_handle::aggregation::AggregateResult;
    use query_coordinator::job_handle::aggregation::AggregationReport;
    use query_coordinator::job_handle::aggregation::AggregationRequest;
    use query_coordinator::job_handle::aggregation::Error;
    use query_coordinator::job_handle::aggregation::Output;
    use query_coordinator::job_handle::aggregation::Request;
    use query_coordinator::job_handle::aggregation::StepTimes;
    use query_coordinator::job_handle::group_table::GroupColumn;
    use query_coordinator::job_handle::group_table::GroupColumnType;
    use query_coordinator::job_handle::group_table::GroupTable;
    use query_coordinator::job_handle::group_table::GroupValue;
    use query_coordinator::job_handle::grouping::GroupRequest;
    use query_coordinator::job_handle::grouping::Groups;
    use serde_json::Value;
    use spider_core::types::id::JobId;
    use tokio_util::sync::CancellationToken;

    use super::Answer;
    use super::AnswerOptions;
    use super::AnswerResult;
    use super::Cli;
    use super::Outcome;
    use super::ServeOptions;
    use super::Status;
    use super::read_lines;
    use super::write_line;

    #[test]
    fn answer_of_a_succeeded_aggregation_has_the_documented_format() -> anyhow::Result<()> {
        assert_eq!(
            answer_line(report(Ok(Output::Values(vec![
                result(Aggregate::CountAll, AggregateValue::Int64(186_287_600)),
                result(
                    Aggregate::Sum(column("a.b", AggregateColumnType::Bigint)),
                    AggregateValue::Int64(i64::MIN),
                ),
                result(
                    Aggregate::Max(column("t.$date", AggregateColumnType::Timestamp)),
                    AggregateValue::Null,
                ),
                result(
                    Aggregate::Count(column("x", AggregateColumnType::Double)),
                    AggregateValue::Int64(0),
                ),
                result(
                    Aggregate::Min(column("x", AggregateColumnType::Double)),
                    AggregateValue::Float64(0.1),
                ),
            ]))))?,
            concat!(
                r#"{"format":1,"status":"succeeded","error":null,"spider_job_id":"1234","#,
                r#""dataset":"default","num_archives":312,"results":["#,
                r#"{"function":"count","column":null,"type":"bigint","value":"186287600"},"#,
                r#"{"function":"sum","column":"a.b","column_type":"bigint","type":"bigint","#,
                r#""value":"-9223372036854775808"},"#,
                r#"{"function":"max","column":"t.$date","column_type":"timestamp","#,
                r#""type":"timestamp_ns","value":null},"#,
                r#"{"function":"count","column":"x","column_type":"double","type":"bigint","#,
                r#""value":"0"},"#,
                r#"{"function":"min","column":"x","column_type":"double","type":"double","#,
                r#""value":"0.1"}],"#,
                r#""times_us":{"connect":1,"resolve":2,"select":3,"submit":4,"run":5,"read":6,"#,
                r#""query":20},"poll_interval_ms":20,"start_unix_ms":1700000000000,"#,
                r#""client_version":""#,
                env!("CARGO_PKG_VERSION"),
                "\"}\n",
            )
        );
        Ok(())
    }

    #[test]
    fn answer_without_a_result_has_a_reason_instead() -> anyhow::Result<()> {
        for (error, expected_status, expected_error) in [
            (
                Error::JobFailed {
                    error_message: "archive x".to_owned(),
                },
                "failed",
                "the Spider job failed: archive x",
            ),
            (
                Error::TimedOut {
                    timeout_secs: NonZeroU64::MIN,
                },
                "failed",
                "the aggregation didn't finish within 1 seconds",
            ),
            (
                Error::Interrupted,
                "cancelled",
                "the aggregation was interrupted",
            ),
            (
                Error::JobAbandoned {
                    spider_job_id: JobId::from(1234),
                    reason: Box::new(Error::Interrupted),
                },
                "cancelled",
                "the aggregation was interrupted; the Spider job 1234 may still run, since its \
                 end wasn't confirmed",
            ),
        ] {
            let answer: Value = serde_json::from_str(&answer_line(report(Err(error)))?)?;
            assert_eq!(answer["status"], expected_status);
            assert_eq!(answer["error"], expected_error);
            assert_eq!(answer.get("results"), None);
        }
        Ok(())
    }

    #[tokio::test]
    async fn error_before_the_start_is_told_with_its_cause_once() -> anyhow::Result<()> {
        let cause = std::io::Error::other("no such file");
        let database_error = Error::from(query_coordinator::Error::from(sqlx::Error::Io(cause)));
        let args = Cli {
            config: "/nonexistent/clp-config.yaml".into(),
            ..parse(&["--stdin"])?
        };
        let Err(missing_config_error) = args.connect().await else {
            anyhow::bail!("the configuration file doesn't exist");
        };
        for (error, expected_status, expected_error) in [
            (
                missing_config_error,
                "failed",
                "failed to load the configuration file: `std::io::Error`: No such file or \
                 directory (os error 2)",
            ),
            (
                anyhow::anyhow!("without a cause"),
                "failed",
                "without a cause",
            ),
            (
                database_error.into(),
                "failed",
                "sqlx error: error communicating with database: no such file",
            ),
            (
                Error::Interrupted.into(),
                "cancelled",
                "the aggregation was interrupted",
            ),
        ] {
            let mut output = Vec::new();
            let answer = Answer::from_error(&answer_options(), &error);
            write_line(&mut output, &answer)?;
            let answer: Value = serde_json::from_slice(&output)?;
            assert_eq!(answer["status"], expected_status);
            assert_eq!(answer["error"], expected_error);
        }
        Ok(())
    }

    #[test]
    fn float_values_read_back_as_the_same_double() -> anyhow::Result<()> {
        for (value, expected) in [
            (f64::NAN, "NaN"),
            (f64::INFINITY, "Infinity"),
            (f64::NEG_INFINITY, "-Infinity"),
            (-0.0, "-0.0"),
            (0.1 + 0.2, "0.30000000000000004"),
            (f64::MAX, "1.7976931348623157e308"),
            (5e-324, "5e-324"),
        ] {
            let text = AnswerResult::from(result(
                Aggregate::Sum(column("x", AggregateColumnType::Double)),
                AggregateValue::Float64(value),
            ))
            .value
            .expect("a double isn't NULL");
            assert_eq!(text, expected);
            let parsed: f64 = text.parse()?;
            assert!(parsed.to_bits() == value.to_bits() || parsed.is_nan() && value.is_nan());
        }
        Ok(())
    }

    #[test]
    fn process_ends_with_the_documented_exit_codes() {
        for (status, expected) in [
            (Status::Succeeded, 0),
            (Status::Failed, 1),
            (Status::Cancelled, 130),
        ] {
            assert_eq!(
                ExitCode::from(Outcome::from(status)),
                ExitCode::from(expected),
                "{status:?}"
            );
        }
    }

    #[test]
    fn arguments_describe_the_aggregation() -> anyhow::Result<()> {
        let defaults = AggregationRequest {
            dataset: DatasetName::default(),
            aggregates: vec!["count(*)".parse()?],
            query_string: NonEmptyString::from_static_str("*"),
            time_range: TimeRange::default(),
            ignore_case: false,
            engine: AggregationEngine::Velox,
            row_filter: RowFilter::Velox,
            timeout_secs: None,
        };
        assert_eq!(
            parse(&["--aggregate", "count(*)"])?.aggregation()?,
            Some(defaults)
        );
        assert_eq!(
            parse(&[
                "--aggregate",
                "sum(a)",
                "--aggregate",
                "min(b)",
                "--query",
                "c: 1",
                "--begin-ts",
                "-5",
                "--end-ts",
                "6",
                "--ignore-case",
                "--engine",
                "loop",
                "--row-filter",
                "clp-s",
                "--timeout-secs",
                "7",
            ])?
            .aggregation()?,
            Some(AggregationRequest {
                dataset: DatasetName::default(),
                aggregates: vec!["sum(a)".parse()?, "min(b)".parse()?],
                query_string: NonEmptyString::from_static_str("c: 1"),
                time_range: TimeRange::new(Some(-5), Some(6))?,
                ignore_case: true,
                engine: AggregationEngine::Loop,
                row_filter: RowFilter::ClpS,
                timeout_secs: NonZeroU64::new(7),
            })
        );
        assert_eq!(
            parse(&["--stdin", "--timeout-secs", "5", "--poll-interval-ms", "1"])?.aggregation()?,
            None
        );
        Ok(())
    }

    #[test]
    fn wrong_arguments_are_refused() {
        const COUNT: [&str; 2] = ["--aggregate", "count(*)"];

        for (args, expected) in [
            (&[][..], ErrorKind::MissingRequiredArgument),
            (&["--aggregate", "avg(a)"], ErrorKind::ValueValidation),
            (
                &["--stdin", "--aggregate", "count(*)"],
                ErrorKind::ArgumentConflict,
            ),
            (&["--stdin", "--query", "*"], ErrorKind::ArgumentConflict),
            (&["--stdin", "--begin-ts", "1"], ErrorKind::ArgumentConflict),
            (&["--stdin", "--end-ts", "1"], ErrorKind::ArgumentConflict),
            (&["--stdin", "--ignore-case"], ErrorKind::ArgumentConflict),
            (
                &["--stdin", "--engine", "velox"],
                ErrorKind::ArgumentConflict,
            ),
            (
                &["--aggregate", "count(*)", "--engine", "presto"],
                ErrorKind::ValueValidation,
            ),
            (
                &["--stdin", "--row-filter", "velox"],
                ErrorKind::ArgumentConflict,
            ),
            (
                &["--aggregate", "count(*)", "--row-filter", "presto"],
                ErrorKind::ValueValidation,
            ),
            (
                &["--stdin", "--poll-interval-ms", "0"],
                ErrorKind::ValueValidation,
            ),
            (
                &["--stdin", "--timeout-secs", "0"],
                ErrorKind::ValueValidation,
            ),
        ] {
            let error = parse(args).expect_err("the arguments are wrong");
            assert_eq!(error.kind(), expected, "{args:?}");
        }
        for args in [
            COUNT.repeat(9),
            [&COUNT[..], &["--begin-ts", "2", "--end-ts", "1"]].concat(),
        ] {
            assert!(
                parse(&args)
                    .expect("each argument is valid")
                    .aggregation()
                    .is_err(),
                "{args:?}"
            );
        }
    }

    #[tokio::test]
    async fn each_line_gets_one_answer_and_broken_ones_do_not_end_the_client() -> anyhow::Result<()>
    {
        let input = [
            r#"{"aggregates":["count(*)"]}"#,
            "{",
            r#"{"aggregates":["count(*)"],"dataset":"other"}"#,
            r#"{"aggregates":["avg(a)"]}"#,
            r#"{"aggregates":[]}"#,
            r#"{"aggregates":["count(*)"],"begin_ts":2,"end_ts":1}"#,
            concat!(
                r#"{"aggregates":["sum(a)","min(b)"],"query":"c: 1","begin_ts":1,"#,
                r#""end_ts":null,"ignore_case":true,"row_filter":"clp-s","timeout_secs":7}"#,
            ),
            r#"{"aggregates":["count(*)"],"engine":"datafusion"}"#,
            r#"{"aggregates":["count(*)"],"engine":"presto"}"#,
        ]
        .join("\n");
        let (outcome, lines, requests) =
            serve_input(input.into_bytes(), &CancellationToken::new()).await?;

        assert_eq!(outcome, Outcome::Succeeded);
        assert_eq!(lines[0], r#"{"format":1,"status":"ready"}"#);
        let statuses: Vec<Value> = lines[1..]
            .iter()
            .map(|line| Ok(serde_json::from_str::<Value>(line)?["status"].clone()))
            .collect::<anyhow::Result<_>>()?;
        assert_eq!(
            statuses,
            [
                "succeeded",
                "failed",
                "failed",
                "failed",
                "failed",
                "failed",
                "succeeded",
                "succeeded",
                "failed"
            ]
        );
        assert!(lines[3].contains("unknown field `dataset`"), "{}", lines[3]);
        assert_eq!(
            requests,
            [
                Request::Values(AggregationRequest {
                    dataset: DatasetName::default(),
                    aggregates: vec!["count(*)".parse()?],
                    query_string: NonEmptyString::from_static_str("*"),
                    time_range: TimeRange::default(),
                    ignore_case: false,
                    engine: AggregationEngine::Velox,
                    row_filter: RowFilter::Velox,
                    timeout_secs: NonZeroU64::new(60),
                }),
                Request::Values(AggregationRequest {
                    dataset: DatasetName::default(),
                    aggregates: vec!["sum(a)".parse()?, "min(b)".parse()?],
                    query_string: NonEmptyString::from_static_str("c: 1"),
                    time_range: TimeRange::new(Some(1), None)?,
                    ignore_case: true,
                    engine: AggregationEngine::Velox,
                    row_filter: RowFilter::ClpS,
                    timeout_secs: NonZeroU64::new(7),
                }),
                Request::Values(AggregationRequest {
                    dataset: DatasetName::default(),
                    aggregates: vec!["count(*)".parse()?],
                    query_string: NonEmptyString::from_static_str("*"),
                    time_range: TimeRange::default(),
                    ignore_case: false,
                    engine: AggregationEngine::DataFusion,
                    row_filter: RowFilter::Velox,
                    timeout_secs: NonZeroU64::new(60),
                }),
            ]
        );
        Ok(())
    }

    #[tokio::test]
    async fn requests_with_groups_have_their_own_fields() -> anyhow::Result<()> {
        let input = [
            r#"{"aggregates":["count(*)"],"group_by":["a"],"order_by":"count(*) desc","limit":10}"#,
            r#"{"aggregates":["count(distinct a)"],"result":"all_pairs","engine":"loop"}"#,
            concat!(
                r#"{"aggregates":["count(*)"],"group_by":["a"],"merge":"direct","query":"c: 1","#,
                r#""begin_ts":1,"ignore_case":true,"timeout_secs":7}"#,
            ),
            r#"{"aggregates":["count(*)"],"group_by":["a"],"merge":"direct","result":"all_pairs"}"#,
            r#"{"aggregates":["count(*)"],"group_by":["a"],"row_filter":"clp-s"}"#,
            r#"{"aggregates":["count(*)"],"group_by":["a"],"result":"top"}"#,
            r#"{"aggregates":["count(*)"],"group_by":["a"],"limit":0}"#,
            r#"{"aggregates":["count(*)"],"limit":1}"#,
            r#"{"aggregates":["count(*)"],"result":"all_pairs"}"#,
            r#"{"aggregates":["count(*)"],"merge":"direct"}"#,
        ]
        .join("\n");
        let (_, lines, requests) =
            serve_input(input.into_bytes(), &CancellationToken::new()).await?;
        let statuses: Vec<_> = lines[1..]
            .iter()
            .map(|line| line.contains(r#""status":"succeeded""#))
            .collect();
        assert_eq!(statuses, [vec![true; 3], vec![false; 7]].concat());

        let counts = GroupRequest {
            dataset: DatasetName::default(),
            groups: Groups {
                group_by: vec![NonEmptyString::from_static_str("a")],
                aggregates: vec![GroupAggregate::CountAll],
                order_by: None,
            },
            limit: None,
            query_string: NonEmptyString::from_static_str("*"),
            time_range: TimeRange::default(),
            ignore_case: false,
            engine: AggregationEngine::DataFusion,
            merge: MapMerge::Aggregators,
            timeout_secs: NonZeroU64::new(60),
        };
        assert_eq!(
            requests,
            [
                Request::Groups(GroupRequest {
                    groups: Groups {
                        order_by: Some(OrderBy {
                            aggregate: 0,
                            descending: true,
                        }),
                        ..counts.groups.clone()
                    },
                    limit: NonZeroU64::new(10),
                    ..counts.clone()
                }),
                Request::Groups(GroupRequest {
                    groups: Groups {
                        group_by: vec![],
                        aggregates: vec![GroupAggregate::CountDistinct(
                            NonEmptyString::from_static_str("a")
                        )],
                        order_by: None,
                    },
                    engine: AggregationEngine::Loop,
                    merge: MapMerge::AggregatorsOfAllPairs,
                    ..counts.clone()
                }),
                Request::Groups(GroupRequest {
                    query_string: NonEmptyString::from_static_str("c: 1"),
                    time_range: TimeRange::new(Some(1), None)?,
                    ignore_case: true,
                    merge: MapMerge::Table,
                    timeout_secs: NonZeroU64::new(7),
                    ..counts
                }),
            ]
        );
        Ok(())
    }

    #[test]
    fn answer_with_groups_has_the_documented_format() -> anyhow::Result<()> {
        let line = answer_line(report(Ok(Output::Groups(GroupTable {
            columns: vec![
                GroupColumn {
                    name: "msg".to_owned(),
                    r#type: GroupColumnType::Varchar,
                },
                GroupColumn {
                    name: "count(*)".to_owned(),
                    r#type: GroupColumnType::Bigint,
                },
            ],
            rows: vec![
                vec![
                    GroupValue::Text("Slow \"query\"".to_owned()),
                    GroupValue::Integer(i64::MIN),
                ],
                vec![GroupValue::Null, GroupValue::Null],
                vec![
                    GroupValue::Shortened {
                        shortened: "x".to_owned(),
                        sha256: "0f".to_owned(),
                    },
                    GroupValue::Integer(0),
                ],
            ],
        }))))?;
        assert!(
            line.starts_with(concat!(
                r#"{"format":1,"status":"succeeded","error":null,"spider_job_id":"1234","#,
                r#""dataset":"default","num_archives":312,"columns":["#,
                r#"{"name":"msg","type":"varchar"},{"name":"count(*)","type":"bigint"}],"#,
                r#""rows":[["Slow \"query\"","-9223372036854775808"],[null,null],"#,
                r#"[{"shortened":"x","sha256":"0f"},"0"]],"times_us":{"connect":1,"#,
            )),
            "{line}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn interrupted_client_takes_no_further_line() -> anyhow::Result<()> {
        let interruption = CancellationToken::new();
        interruption.cancel();
        let input = br#"{"aggregates":["count(*)"]}"#.to_vec();
        let (outcome, lines, requests) = serve_input(input, &interruption).await?;
        assert_eq!(outcome, Outcome::Interrupted);
        assert_eq!(lines.len(), 1);
        assert_eq!(requests, &[]);
        Ok(())
    }

    /// # Returns
    ///
    /// The arguments for the default dataset, with `args` in addition, on success.
    ///
    /// # Errors
    ///
    /// ## Forwarded from calls
    ///
    /// * [`Cli::try_parse_from`]'s errors.
    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        const REQUIRED: [&str; 5] = ["clp-aggregate", "--config", "c", "--dataset", "default"];

        Cli::try_parse_from(REQUIRED.iter().chain(args))
    }

    /// Serves `input` with a stand-in for the runner whose aggregations all succeed.
    ///
    /// # Returns
    ///
    /// A tuple on success, containing:
    ///
    /// * The outcome.
    /// * The lines of the output.
    /// * The aggregations that were run.
    ///
    /// # Errors
    ///
    /// ## Forwarded from calls
    ///
    /// * [`ServeOptions::serve`]'s errors.
    /// * [`String::from_utf8`]'s errors.
    async fn serve_input(
        input: Vec<u8>,
        interruption: &CancellationToken,
    ) -> anyhow::Result<(Outcome, Vec<String>, Vec<Request>)> {
        let requests = Mutex::new(Vec::new());
        let mut output = Vec::new();
        let outcome = ServeOptions {
            answer: answer_options(),
            timeout_secs: NonZeroU64::new(60),
        }
        .serve(
            async |request| {
                requests
                    .lock()
                    .expect("no aggregation panicked")
                    .push(request);
                report(Ok(Output::Values(Vec::new())))
            },
            read_lines(std::io::Cursor::new(input)),
            &mut output,
            interruption,
        )
        .await?;
        let lines = String::from_utf8(output)?
            .lines()
            .map(str::to_owned)
            .collect();
        let requests = requests.into_inner().expect("no aggregation panicked");
        Ok((outcome, lines, requests))
    }

    /// # Returns
    ///
    /// The line that answers an aggregation with the given report on success.
    ///
    /// # Errors
    ///
    /// ## Forwarded from calls
    ///
    /// * [`write_line`]'s errors.
    /// * [`String::from_utf8`]'s errors.
    fn answer_line(report: AggregationReport) -> anyhow::Result<String> {
        let mut output = Vec::new();
        write_line(&mut output, &Answer::from_report(&answer_options(), report))?;
        Ok(String::from_utf8(output)?)
    }

    /// # Returns
    ///
    /// Options for the default dataset.
    fn answer_options() -> AnswerOptions {
        AnswerOptions {
            dataset: DatasetName::default(),
            poll_interval_ms: NonZeroU64::new(20).expect("20 is positive"),
            connect: Some(Duration::from_micros(1)),
        }
    }

    /// # Returns
    ///
    /// A report with the given result whose steps took 2, 3, 4, 5 and 6 microseconds.
    fn report(result: Result<Output, Error>) -> AggregationReport {
        AggregationReport {
            result,
            spider_job_id: Some(JobId::from(1234)),
            num_archives: Some(312),
            times: StepTimes {
                resolve: Some(Duration::from_micros(2)),
                select: Some(Duration::from_micros(3)),
                submit: Some(Duration::from_micros(4)),
                run: Some(Duration::from_micros(5)),
                read: Some(Duration::from_micros(6)),
                total: Duration::from_micros(20),
            },
            start_unix_millisecs: 1_700_000_000_000,
        }
    }

    /// # Returns
    ///
    /// The aggregate with its value.
    const fn result(aggregate: Aggregate, value: AggregateValue) -> AggregateResult {
        AggregateResult { aggregate, value }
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
}
