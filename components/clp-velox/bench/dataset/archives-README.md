# MongoDB archives for reuse, 66 archives from 65 tasks

**To make these archives again, raise CLP's target archive size from its default of 256 MiB to 1 GiB.** The default gives 260 archives instead of 66. In `etc/clp-config.yaml` of your deployment, before CLP starts:

```yaml
archive_output:
  target_archive_size: 1073741824  # 1 GiB instead of the default 268435456 (256 MiB)
```

If the file already has `archive_output:`, add only the second line there. Then compress all 260 files in one job, with `--timestamp-key 't.$date'`. The reason: CLP fills a compression task with raw files until it reaches the target, and all files but the last are just above 256 MiB. With the default each file fills a task alone, and with 1 GiB four files share one, which makes 65 tasks.

One task wrote two archives, because it reached the package's limit for encoded data, 288 MiB (`target_segment_size` + `target_dictionaries_size`).

**Use these archives, and not new ones, to compare engines,** and check them with `SHA256SUMS` first. CLP takes the files in the order in which the file system lists the directory, so a new ingestion can group them differently and give a slightly different number of archives.

LAB's setup has 65 archives, but not the same ones: it joins the files into one and makes one `clp-s` run with `--target-encoded-size 268435456`, which limits the encoded data and not the raw logs.

LAB's MongoDB dataset, compressed by one job of the CLP package into the dataset `mongodb`, with the timestamp key `t.$date`. All settings except the target archive size are CLP's defaults. `versions.txt` has the revisions, images, settings and the archive format.

| | |
| --- | --- |
| Raw logs | 260 files, 69,582,861,765 bytes, 186,287,600 events, 2023-03-22 03:34:54.576 to 14:18:50.756 UTC |
| Archives | One per task of four raw files, and a second one for one task. 66 single-file `clp-s` archives with 351,723,183 bytes: 65 with 3.6 to 8.9 MB and one with 0.13 MB, named by their UUID |

| Path | Content |
| --- | --- |
| `archives/mongodb/` | The archives |
| `clp-metadata.sql`, `clp-metadata-schema.sql` | Rows and `CREATE TABLE` statements of `clp_datasets`, `clp_archives`, `clp_long_span_archives` (empty), `clp_column_metadata` and `compression_jobs`. These include all tables that the Presto connector reads: datasets, archives and column metadata |
| `checks/per-archive.jsonl` | Events, time range, and the exact result of each benchmark query for each archive |
| `checks/queries.json` | The queries these results belong to |
| `checks/*.tsv` | The metadata as text |
| `SHA256SUMS` | Checksums of everything except this file: `sha256sum --check --quiet SHA256SUMS` |
| `load.sh` | Loads the dataset |

All of it is read-only. Don't use this directory as a deployment's archive output directory.

**All archives are checked:** each was decompressed, and an oracle that doesn't use CLP computed all queries from the text. Together they give exactly the results from the raw logs, and each archive has the events and the time range that the metadata says.

## Load

- **Into a fresh CLP deployment** with `fs` storage and without a retention period (the events are from 2023, so any period makes the archives expired):

  ```bash
  ./load.sh deployment <the deployment's archive output directory> <CLP database container>
  ```

  The archives are hard-linked if possible. Deleting one in a deployment doesn't affect the saved one, but its mode is shared.
- **For Presto**, only the metadata, into an empty database:

  ```bash
  ./load.sh metadata <MariaDB or MySQL container> <database name>
  ```

  The database says that the archives are in `/var/data/archives/mongodb`. Mount `archives/` at `/var/data/archives` in the Presto workers. The table prefix is `clp_`, and the table is `clp.default.mongodb`.

The archives have format 0.7.0. The connector `cbe063b` builds CLP `d83131f6`, which has the same format version.
