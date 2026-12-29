# CLP TDL Package

This component contains implementations of CLP tasks that run on Spider. These tasks are built into
a shared library that conforms to the Spider Task Definition Language (TDL) package specification.

## Tasks

This component bundles all supported CLP tasks into a single TDL package. The available tasks are
documented below.

### Compression

* `compression::clp_s_s3_compress`: Compress S3 inputs using `clp-s`.
* `compression::clp_s_fs_compress`: Compress filesystem inputs using `clp-s`.
* `compression::commit`: Commit compression task outcomes to the CLP metadata database.

### Query

* `query::clp_s_search`: Search a single archive using the `clp-s` engine.
* `query::count_timeline`: Count a single archive's matching events per time bucket into the
  query's timeline collection in the results cache. The count isn't limited by the query's result
  limit.
* `query::commit_timeline`: Merge per-archive timeline buckets in the results cache and publish
  the completed histogram after all archive tasks succeed.
* `query::clp_s_extract_json`: Extract a single archive's log events as ordered JSON chunks and
  publish them to the stream output.
* `query::clp_s_aggregate`: Compute the counts, sums, minimums and maximums of a query over a single
  archive with the query's engine: `velox`, `datafusion` or `loop`. The task has no outputs: it updates one Spider aggregator per distinct
  aggregate, and the aggregators combine the archives' values.

#### Top-N search

A search with a result limit N can stop opening archives once it holds N hits that are all newer
than anything the remaining archives can contain. These tasks search the selected archives in
batches, newest first, and stop when no remaining archive can change the result.

* `query::launch_top_n_query_subtrees`: Start a top-N search: submit the first hit batch and, if
  the query requests a timeline, a child job that runs `query::count_timeline` on every selected
  archive.
* `query::clp_s_top_n_search`: Search a single archive of a hit batch, instead of
  `query::clp_s_search`, if `query_coordinator.top_n_hit_aggregators` is `min_sum`. The searches of
  all batches share the minimum timestamp and the number of the hits they stored through two Spider
  aggregators. Once at least N hits are counted, the minimum is a cutoff: archives that end before
  it are skipped, and others are only searched from it on.
* `query::clp_s_top_n_search_with_cutoff`: Like `query::clp_s_top_n_search`, but if the setting is
  `cutoff`. Each search that stored hits reads the current top-N cutoff from the results cache, and
  the searches share the latest one through a Spider aggregator. A second one sums up the numbers of
  the hits they stored, for the task that finishes the batch.
* `query::clp_s_top_n_search_with_hit_ranges`: Like `query::clp_s_top_n_search`, but if the setting
  is `nth_largest`. Each search that stored hits reports them as at most
  `query_coordinator.top_n_max_hit_ranges` ranges, each with its number of hits and their minimum
  timestamp, to a Spider aggregator whose value is a cutoff: a bound for the timestamp of the Nth
  newest hit. A second one sums up the numbers of the hits, for the task that finishes the batch.
* `query::finish_hit_batch`: Run after every search in a hit batch succeeds. Read the current
  top-N cutoff from the results cache, drop the archives that can no longer contribute, and submit
  the next hit batch if any archives remain. This batch contains all of them if
  `query_coordinator.top_n_batch_policy` is `all_remaining`. Return the CLP query job ID.
* `query::finish_hit_batch_with_aggregators`: Like `query::finish_hit_batch`, but for a batch whose
  searches share aggregators. The results cache is only read if the aggregators can't tell the
  batch's progress: once at least N hits are counted, `min_sum` has no exact cutoff, and `cutoff`
  has none if no search could read one. With `nth_largest`, it's never read.
* `query::publish_hits`: Mark the search's hit table as complete in the results cache, so it can be
  read before the timeline finishes. It runs as the commit task of the first hit batch, after every
  batch of the hit search succeeds.
