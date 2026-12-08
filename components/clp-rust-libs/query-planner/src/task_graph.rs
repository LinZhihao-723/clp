//! Construction of task graphs and their positional inputs for search queries.

use std::collections::HashMap;
use std::collections::hash_map::Entry;

use clp_rust_utils::job_config::QueryJobId;
use clp_rust_utils::job_config::QueryOutput;
use clp_rust_utils::job_config::SearchQuery;
use spider_core::task::DataTypeDescriptor;
use spider_core::task::ExecutionPolicy;
use spider_core::task::TaskDescriptor;
use spider_core::task::TaskGraph;
use spider_core::task::TdlContext;
use spider_core::task::TerminationTaskDescriptor;
use spider_core::task::ValueTypeDescriptor;
use spider_core::types::io::TaskGraphInput;
use spider_core::types::io::TaskGraphInputBuilder;

use crate::Error;
use crate::SearchPlanningInput;
use crate::archive::ArchiveMetadata;

/// Builds the `query::commit_timeline` termination task that publishes a query's timeline.
///
/// Spider may accept cancellation while the commit task runs. Published timeline data must remain
/// hidden unless the query job reaches its successful terminal state.
///
/// # Returns
///
/// The commit task if the query's output has a timeline, or [`None`] otherwise.
pub fn timeline_commit_task(output: &QueryOutput) -> Option<TerminationTaskDescriptor> {
    output.has_timeline().then(|| TerminationTaskDescriptor {
        tdl_context: TdlContext {
            package: CLP_TDL_PACKAGE_NAME.to_owned(),
            task_func: "query::commit_timeline".to_owned(),
        },
        execution_policy: Some(ExecutionPolicy {
            max_num_retry: 3,
            max_num_instances: 1,
            ..ExecutionPolicy::default()
        }),
    })
}

/// Builds archive-search tasks and an optional termination task that runs after all of them.
///
/// For a commit task with no archives, the graph contains the commit task as its single regular
/// task.
///
/// # Returns
///
/// A tuple on success, containing:
///
/// * The constructed task graph.
/// * The task graph's positional input.
///
/// # Errors
///
/// ## Forwarded from calls
///
/// * [`TaskGraph::new`]'s errors.
/// * [`ValueTypeDescriptor::struct_from_name`]'s errors.
/// * [`TaskGraph::insert_task`]'s errors.
/// * [`TaskGraphInputBuilder::create_shared_input_payload`]'s errors.
/// * [`TaskGraphInputBuilder::append_shared_task_input`]'s errors.
/// * [`TaskGraphInputBuilder::append_task_input`]'s errors.
pub fn build_query_task_graph(
    query_job_id: QueryJobId,
    query: &SearchQuery,
    output: &QueryOutput,
    archives_to_search: Vec<(ArchiveMetadata, ExecutionPolicy)>,
    commit_task: Option<TerminationTaskDescriptor>,
) -> Result<(TaskGraph, TaskGraphInput), Error> {
    const QUERY_TASK_FUNC: &str = "query::clp_s_search";

    if archives_to_search.is_empty()
        && let Some(commit_task) = commit_task
    {
        let mut graph = TaskGraph::new(None, None)?;
        graph.insert_task(TaskDescriptor {
            tdl_context: commit_task.tdl_context,
            execution_policy: commit_task.execution_policy,
            inputs: vec![],
            outputs: vec![],
            input_sources: None,
            wait_for: Vec::new(),
        })?;
        return Ok((graph, TaskGraphInputBuilder::new().build()));
    }
    let mut graph = TaskGraph::new(commit_task, None)?;

    let mut inputs = TaskGraphInputBuilder::new();
    let query_job_id_input = inputs.create_shared_input_payload(&query_job_id)?;
    let query_input = inputs.create_shared_input_payload(query)?;
    let output_input = inputs.create_shared_input_payload(output)?;
    let mut dataset_inputs = HashMap::new();
    for (archive, execution_policy) in archives_to_search {
        graph.insert_task(TaskDescriptor {
            tdl_context: TdlContext {
                package: CLP_TDL_PACKAGE_NAME.to_owned(),
                task_func: QUERY_TASK_FUNC.to_owned(),
            },
            execution_policy: Some(execution_policy),
            inputs: vec![
                DataTypeDescriptor::Value(ValueTypeDescriptor::int32()),
                DataTypeDescriptor::Value(ValueTypeDescriptor::struct_from_name("SearchQuery")?),
                DataTypeDescriptor::Value(ValueTypeDescriptor::struct_from_name("DatasetName")?),
                DataTypeDescriptor::Value(ValueTypeDescriptor::struct_from_name("NonEmptyString")?),
                DataTypeDescriptor::Value(ValueTypeDescriptor::struct_from_name("QueryOutput")?),
            ],
            outputs: vec![],
            input_sources: None,
            wait_for: Vec::new(),
        })?;
        inputs.append_shared_task_input(query_job_id_input)?;
        inputs.append_shared_task_input(query_input)?;
        let dataset_input = match dataset_inputs.entry(archive.dataset) {
            Entry::Occupied(entry) => *entry.get(),
            Entry::Vacant(entry) => {
                let input = inputs.create_shared_input_payload(entry.key())?;
                *entry.insert(input)
            }
        };
        inputs.append_shared_task_input(dataset_input)?;
        inputs.append_task_input(&archive.uuid)?;
        inputs.append_shared_task_input(output_input)?;
    }

    Ok((graph, inputs.build()))
}

/// Builds the task graph that searches the selected archives of a search query job.
///
/// The timeline commit task is attached only if `commits_timeline` is set and the query's output
/// has a timeline.
///
/// # Returns
///
/// [`None`] on success if there are no archives to search and no timeline is committed; otherwise,
/// a tuple on success, containing:
///
/// * The constructed task graph.
/// * The task graph's positional input.
///
/// # Errors
///
/// ## Forwarded from calls
///
/// * [`build_query_task_graph`]'s errors.
pub fn build_plan(
    input: &SearchPlanningInput,
    archives_to_search: Vec<(ArchiveMetadata, ExecutionPolicy)>,
    commits_timeline: bool,
) -> Result<Option<(TaskGraph, TaskGraphInput)>, Error> {
    let output = &input.query_job_config.output;
    let commit_task = timeline_commit_task(output).filter(|_| commits_timeline);
    // A timeline still needs a commit task to publish an empty result.
    if archives_to_search.is_empty() && commit_task.is_none() {
        return Ok(None);
    }

    build_query_task_graph(
        input.query_job_id,
        &input.query_job_config.query,
        output,
        archives_to_search,
        commit_task,
    )
    .map(Some)
}

/// Builds the root graph of a search query job planned in Spider: a `query::plan_search` task that
/// submits the search tasks as a child job, and the timeline commit task, if any.
///
/// # Returns
///
/// A tuple on success, containing:
///
/// * The constructed task graph.
/// * The task graph's positional input.
///
/// # Errors
///
/// ## Forwarded from calls
///
/// * [`TaskGraph::new`]'s errors.
/// * [`ValueTypeDescriptor::struct_from_name`]'s errors.
/// * [`TaskGraph::insert_task`]'s errors.
/// * [`TaskGraphInputBuilder::append_task_input`]'s errors.
pub fn build_search_planning_task_graph(
    input: &SearchPlanningInput,
) -> Result<(TaskGraph, TaskGraphInput), Error> {
    let mut graph = TaskGraph::new(timeline_commit_task(&input.query_job_config.output), None)?;
    graph.insert_task(TaskDescriptor {
        tdl_context: TdlContext {
            package: CLP_TDL_PACKAGE_NAME.to_owned(),
            task_func: "query::plan_search".to_owned(),
        },
        execution_policy: Some(ExecutionPolicy {
            max_num_retry: 0,
            max_num_instances: 1,
            ..ExecutionPolicy::default()
        }),
        inputs: vec![DataTypeDescriptor::Value(
            ValueTypeDescriptor::struct_from_name("SearchPlanningInput")?,
        )],
        outputs: vec![],
        input_sources: None,
        wait_for: Vec::new(),
    })?;

    let mut inputs = TaskGraphInputBuilder::new();
    inputs.append_task_input(input)?;
    Ok((graph, inputs.build()))
}

// NOTE: Keep the task names and the input orders in sync with the TDL package definitions.
const CLP_TDL_PACKAGE_NAME: &str = "clp";

#[cfg(test)]
mod tests {
    use std::num::NonZeroU16;
    use std::num::NonZeroU64;
    use std::num::NonZeroUsize;

    use clp_rust_utils::dataset::DatasetName;
    use clp_rust_utils::dataset::NonEmptyDatasetNames;
    use clp_rust_utils::job_config::Aggregation;
    use clp_rust_utils::job_config::NetworkOutput;
    use clp_rust_utils::job_config::QueryJobConfig;
    use clp_rust_utils::job_config::QueryOutput;
    use clp_rust_utils::job_config::ResultsCacheOutput;
    use clp_rust_utils::job_config::SearchQuery;
    use clp_rust_utils::job_config::TimeRange;
    use clp_rust_utils::types::PositiveI64;
    use clp_rust_utils::types::SessionToken;
    use clp_rust_utils::types::non_empty_string::ExpectedNonEmpty;
    use non_empty_string::NonEmptyString;
    use spider_core::task::ExecutionPolicy;

    use super::build_plan;
    use super::build_query_task_graph;
    use super::build_search_planning_task_graph;
    use super::timeline_commit_task;
    use crate::ArchiveSelectionOptions;
    use crate::SearchPlanningInput;
    use crate::archive::ArchiveMetadata;

    #[test]
    fn commit_task_is_attached_only_for_count_by_time_output() -> anyhow::Result<()> {
        let query = SearchQuery {
            datasets: NonEmptyDatasetNames::try_from(vec![DatasetName::default()])?,
            query_string: NonEmptyString::from_static_str("*"),
            time_range: TimeRange::default(),
            ignore_case: false,
        };
        for (output, has_commit) in [
            (
                QueryOutput::ResultsCache(ResultsCacheOutput {
                    max_num_results: None,
                    aggregation: Some(Aggregation::CountByTime {
                        bucket_size_millisecs: PositiveI64::new(60_000)
                            .expect("60,000 is positive"),
                    }),
                }),
                true,
            ),
            (
                QueryOutput::ResultsCache(ResultsCacheOutput {
                    max_num_results: None,
                    aggregation: None,
                }),
                false,
            ),
            (
                QueryOutput::Network(NetworkOutput {
                    host: NonEmptyString::from_static_str("localhost"),
                    port: NonZeroU16::new(1234).expect("1,234 is nonzero"),
                    session_token: SessionToken::from(uuid::Uuid::nil()),
                }),
                false,
            ),
        ] {
            let (graph, _) = build_query_task_graph(
                42,
                &query,
                &output,
                vec![(
                    ArchiveMetadata {
                        uuid: "00000000-0000-0000-0000-000000000001".parse()?,
                        dataset: DatasetName::default(),
                        uncompressed_size: 1,
                        end_timestamp: 0,
                    },
                    ExecutionPolicy::default(),
                )],
                timeline_commit_task(&output),
            )?;
            let commit = graph.get_commit_task_descriptor();
            assert_eq!(commit.is_some(), has_commit);
            if let Some(commit) = commit {
                assert_eq!(commit.tdl_context.package, "clp");
                assert_eq!(commit.tdl_context.task_func, "query::commit_timeline");
                let policy = commit
                    .execution_policy
                    .as_ref()
                    .expect("commit policy is set");
                assert_eq!(policy.max_num_retry, 3);
                assert_eq!(policy.max_num_instances, 1);
            }
        }
        Ok(())
    }

    #[test]
    fn empty_timeline_uses_a_regular_commit_task() -> anyhow::Result<()> {
        let query = SearchQuery {
            datasets: NonEmptyDatasetNames::try_from(vec![DatasetName::default()])?,
            query_string: NonEmptyString::from_static_str("*"),
            time_range: TimeRange::default(),
            ignore_case: false,
        };
        let output = QueryOutput::ResultsCache(ResultsCacheOutput {
            max_num_results: None,
            aggregation: Some(Aggregation::CountByTime {
                bucket_size_millisecs: PositiveI64::new(60_000).expect("60,000 is positive"),
            }),
        });
        let (graph, inputs) =
            build_query_task_graph(42, &query, &output, vec![], timeline_commit_task(&output))?;
        assert_eq!(graph.get_num_tasks(), 1);
        assert_eq!(graph.get_commit_task_descriptor(), None);
        assert_eq!(inputs.get_positional_inputs(), &[]);
        let commit = graph.get_task(0).expect("the graph contains one task");
        assert_eq!(commit.get_tdl_context().package, "clp");
        assert_eq!(commit.get_tdl_context().task_func, "query::commit_timeline");
        assert_eq!(commit.get_input_dep_indices(), &Vec::<usize>::new());
        assert_eq!(commit.get_output_dep_indices(), &Vec::<usize>::new());
        assert_eq!(commit.get_execution_policy().max_num_retry, 3);
        assert_eq!(commit.get_execution_policy().max_num_instances, 1);
        Ok(())
    }

    #[test]
    fn search_planning_graph_carries_its_input_to_one_planning_task() -> anyhow::Result<()> {
        for (output, has_commit) in [
            (
                QueryOutput::ResultsCache(ResultsCacheOutput {
                    max_num_results: None,
                    aggregation: Some(Aggregation::CountByTime {
                        bucket_size_millisecs: PositiveI64::new(60_000)
                            .expect("60,000 is positive"),
                    }),
                }),
                true,
            ),
            (QueryOutput::File {}, false),
        ] {
            let input = search_planning_input(output);
            let (graph, inputs) = build_search_planning_task_graph(&input)?;

            assert_eq!(graph.get_num_tasks(), 1);
            let task = graph.get_task(0).expect("the graph contains one task");
            assert_eq!(task.get_tdl_context().package, "clp");
            assert_eq!(task.get_tdl_context().task_func, "query::plan_search");
            assert_eq!(task.get_execution_policy().max_num_retry, 0);
            assert_eq!(task.get_execution_policy().max_num_instances, 1);
            assert_eq!(
                graph.get_commit_task_descriptor(),
                timeline_commit_task(&input.query_job_config.output).as_ref()
            );
            assert_eq!(graph.get_commit_task_descriptor().is_some(), has_commit);

            let [spider_core::types::io::TaskGraphInputEntry::ValuePayload(payload)] =
                inputs.get_positional_inputs()
            else {
                panic!(
                    "expected one value payload, got {:?}",
                    inputs.get_positional_inputs()
                );
            };
            assert_eq!(
                rmp_serde::from_slice::<SearchPlanningInput>(payload)?,
                input
            );
        }
        Ok(())
    }

    #[test]
    fn build_plan_commits_timeline_only_if_requested() -> anyhow::Result<()> {
        let timeline_output = QueryOutput::ResultsCache(ResultsCacheOutput {
            max_num_results: None,
            aggregation: Some(Aggregation::CountByTime {
                bucket_size_millisecs: PositiveI64::new(60_000).expect("60,000 is positive"),
            }),
        });
        let archive = (
            ArchiveMetadata {
                uuid: "00000000-0000-0000-0000-000000000001".parse()?,
                dataset: DatasetName::default(),
                uncompressed_size: 1,
                end_timestamp: 0,
            },
            ExecutionPolicy::default(),
        );
        for (output, archives_to_search, commits_timeline, expected_task_funcs, has_commit) in [
            (
                timeline_output.clone(),
                vec![archive.clone()],
                true,
                Some(vec!["query::clp_s_search"]),
                true,
            ),
            (
                timeline_output.clone(),
                vec![archive.clone()],
                false,
                Some(vec!["query::clp_s_search"]),
                false,
            ),
            (
                timeline_output.clone(),
                vec![],
                true,
                Some(vec!["query::commit_timeline"]),
                false,
            ),
            (timeline_output, vec![], false, None, false),
            (
                QueryOutput::File {},
                vec![archive.clone()],
                true,
                Some(vec!["query::clp_s_search"]),
                false,
            ),
            (
                QueryOutput::File {},
                vec![archive],
                false,
                Some(vec!["query::clp_s_search"]),
                false,
            ),
            (QueryOutput::File {}, vec![], true, None, false),
            (QueryOutput::File {}, vec![], false, None, false),
        ] {
            let input = search_planning_input(output);
            let plan = build_plan(&input, archives_to_search, commits_timeline)?;

            let task_funcs = plan.as_ref().map(|(graph, _)| {
                (0..graph.get_num_tasks())
                    .map(|task_index| {
                        graph
                            .get_task(task_index)
                            .expect("the task index is in range")
                            .get_tdl_context()
                            .task_func
                            .as_str()
                    })
                    .collect::<Vec<_>>()
            });
            assert_eq!(task_funcs, expected_task_funcs);
            let commit = plan
                .as_ref()
                .and_then(|(graph, _)| graph.get_commit_task_descriptor());
            assert_eq!(
                commit,
                timeline_commit_task(&input.query_job_config.output)
                    .as_ref()
                    .filter(|_| has_commit)
            );
        }
        Ok(())
    }

    fn search_planning_input(output: QueryOutput) -> SearchPlanningInput {
        SearchPlanningInput {
            query_job_id: 42,
            query_job_config: QueryJobConfig {
                query: SearchQuery {
                    datasets: NonEmptyDatasetNames::try_from(vec![DatasetName::default()])
                        .expect("one dataset is non-empty"),
                    query_string: NonEmptyString::from_static_str("*NonDFS*"),
                    time_range: TimeRange::new(Some(100), Some(300))
                        .expect("the time range is ordered"),
                    ignore_case: true,
                },
                output,
            },
            job_creation_timestamp_millisecs: 1_700_000_000_000,
            archive_selection_options: ArchiveSelectionOptions {
                archive_retention_period_millisecs: NonZeroU64::new(60_000),
                max_datasets_per_query: NonZeroUsize::new(10),
            },
            query_task_max_retry: 5,
        }
    }
}
