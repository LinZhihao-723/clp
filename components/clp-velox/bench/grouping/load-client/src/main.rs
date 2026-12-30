//! Runs all aggregations of stdin at the same time over one [`AggregationRunner`], so that they
//! share its connections to the CLP database and to Spider. `clp-aggregate --stdin` runs them one
//! after the other. A line is `<number> <request of clp-aggregate>`, its answer `<number> <answer>`.

use std::cell::Cell;
use std::io::BufRead;
use std::io::Write;
use std::num::NonZeroU64;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use anyhow::Context;
use clap::Parser;
use clp_rust_utils::clp_config::package::config::Config;
use clp_rust_utils::clp_config::package::credentials;
use clp_rust_utils::dataset::DatasetName;
use clp_rust_utils::job_config::TimeRange;
use clp_rust_utils::serde::yaml;
use clp_rust_utils::task_io::query::aggregation::AggregationEngine;
use clp_rust_utils::task_io::query::grouping::MapMerge;
use non_empty_string::NonEmptyString;
use query_coordinator::job_handle::aggregation::AggregationReport;
use query_coordinator::job_handle::aggregation::AggregationRunner;
use query_coordinator::job_handle::aggregation::Output;
use query_coordinator::job_handle::aggregation::Request;
use query_coordinator::job_handle::grouping::GroupRequest;
use query_coordinator::job_handle::grouping::RawGroups;
use serde::Deserialize;
use serde_json::Value;
use serde_json::json;
use tokio::signal::unix::SignalKind;
use tokio::signal::unix::signal;
use tokio::sync::mpsc;
use tokio::task::LocalSet;
use tokio_util::sync::CancellationToken;

#[derive(Parser)]
struct Cli {
    #[arg(long)]
    config: PathBuf,

    #[arg(long)]
    dataset: DatasetName,

    #[arg(long)]
    poll_interval_ms: NonZeroU64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Line {
    query: String,
    group_by: Vec<String>,
    aggregates: Vec<String>,

    #[serde(default)]
    order_by: Option<String>,

    #[serde(default)]
    limit: Option<NonZeroU64>,

    engine: AggregationEngine,

    #[serde(default)]
    result: Option<String>,

    #[serde(default)]
    merge: Option<String>,

    timeout_secs: NonZeroU64,
}

impl Line {
    fn into_request(self, dataset: DatasetName) -> anyhow::Result<Request> {
        let groups = RawGroups {
            group_by: &self.group_by,
            aggregates: &self.aggregates,
            order_by: self.order_by.as_deref(),
        };
        anyhow::ensure!(groups.is_grouping(), "only queries with groups");
        Ok(Request::Groups(GroupRequest {
            dataset,
            groups: groups.parse()?,
            limit: self.limit,
            query_string: NonEmptyString::new(self.query)
                .map_err(|_| anyhow::anyhow!("the query is empty"))?,
            time_range: TimeRange::new(None, None)?,
            ignore_case: false,
            engine: self.engine,
            merge: match (self.merge.as_deref(), self.result.as_deref()) {
                (None, None) => MapMerge::Aggregators,
                (None, Some("all_pairs")) => MapMerge::AggregatorsOfAllPairs,
                (Some("direct"), None) => MapMerge::Table,
                other => anyhow::bail!("unknown merge and result: {other:?}"),
            },
            timeout_secs: Some(self.timeout_secs),
        }))
    }
}

fn answer_of(report: AggregationReport) -> Value {
    let micros = |time: Option<Duration>| time.map(|time| time.as_micros() as u64);
    let times = report.times;
    let mut answer = json!({
        "status": "succeeded",
        "error": null,
        "spider_job_id": report.spider_job_id.map(|id| id.to_string()),
        "num_archives": report.num_archives,
        "times_us": {
            "resolve": micros(times.resolve),
            "select": micros(times.select),
            "submit": micros(times.submit),
            "run": micros(times.run),
            "read": micros(times.read),
            "query": micros(Some(times.total)),
        },
    });
    match report.result {
        Ok(Output::Groups(table)) => {
            answer["columns"] = json!(table.columns);
            answer["rows"] = json!(table.rows);
        }
        Ok(Output::Values(_)) => {
            answer["status"] = json!("failed");
            answer["error"] = json!("an answer without groups");
        }
        Err(error) => {
            answer["status"] = json!("failed");
            answer["error"] = json!(error.to_string());
        }
    }
    answer
}

async fn answer(
    line: &str,
    dataset: DatasetName,
    runner: &AggregationRunner,
    interruption: &CancellationToken,
) -> Value {
    let request = serde_json::from_str::<Line>(line)
        .context("invalid request")
        .and_then(|line| line.into_request(dataset));
    match request {
        Ok(request) => answer_of(runner.run(&request, interruption).await),
        Err(error) => json!({"status": "failed", "error": format!("{error:#}")}),
    }
}

fn print_line(line: &str) {
    let mut output = std::io::stdout().lock();
    output
        .write_all(format!("{line}\n").as_bytes())
        .and_then(|()| output.flush())
        .expect("stdout should be open");
}

async fn serve(args: Cli) -> anyhow::Result<()> {
    let config: Config =
        yaml::from_path(&args.config).context("failed to load the configuration")?;
    let runner = AggregationRunner::connect(
        &config,
        &credentials::Database::from_env()?,
        Duration::from_millis(args.poll_interval_ms.get()),
    )
    .await?;
    let runner = Rc::new(runner);
    let interruption = CancellationToken::new();
    let mut sigterm = signal(SignalKind::terminate())?;
    let on_signal = interruption.clone();
    tokio::task::spawn_local(async move {
        sigterm.recv().await;
        on_signal.cancel();
    });

    let (sender, mut lines) = mpsc::unbounded_channel();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            if sender.send(line).is_err() {
                break;
            }
        }
    });
    print_line(&json!({"status": "ready"}).to_string());
    let num_open = Rc::new(Cell::new(0_usize));
    while let Some(line) = lines.recv().await {
        let (number, request) = line.split_once(' ').context("a line without a number")?;
        let (number, request) = (number.to_owned(), request.to_owned());
        let (dataset, runner) = (args.dataset.clone(), Rc::clone(&runner));
        let (interruption, num_open) = (interruption.clone(), Rc::clone(&num_open));
        num_open.set(num_open.get() + 1);
        tokio::task::spawn_local(async move {
            let answer = answer(&request, dataset, &runner, &interruption).await;
            print_line(&format!("{number} {answer}"));
            num_open.set(num_open.get() - 1);
        });
    }
    while num_open.get() > 0 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let args = Cli::parse();
    if let Err(error) = LocalSet::new().run_until(serve(args)).await {
        print_line(&json!({"status": "failed", "error": format!("{error:#}")}).to_string());
        return Err(error);
    }
    Ok(())
}
