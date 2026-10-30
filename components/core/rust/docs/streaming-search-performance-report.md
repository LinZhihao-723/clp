# Streaming search performance report

End-to-end streaming search on Spider with the Rust reader (Spider+Rust), compared with the old CLP
package path (Celery + the C++ `clp-s` CLI) and with Presto (CLP connector), after the search-path
optimizations. Spider+Rust is the reader with every optimization below (rows 1–8) plus the
service-side changes. The details of each optimization are in [`design.md`](design.md) (Part 2 §16)
and [`streaming-search-integration-with-spider.md`](streaming-search-integration-with-spider.md)
(§10); the benchmark method is in [`prototyping-and-benchmark.md`](prototyping-and-benchmark.md)
(Part 4).

## Summary at 16 workers

Median end-to-end time in ms. Speedups are old time ÷ new time, so above 1× means the second system
is faster.

| Query | Results | Presto pushdown | Old package (Celery + C++ CLI) | Presto | Spider+Rust | Presto over Celery | Spider+Rust over Celery | Spider+Rust over Presto |
|---|---|---|---|---|---|---|---|---|
| q1 | 1,087 | Yes: `LIKE '<prefix>%'` | 8,298 | 1,189 | 595 | 7.0× | 14× | 2.0× |
| q2 | 107,226 | Yes: `LIKE '%<suffix>\n'` | 11,334 | 5,985 | 2,908 | 1.9× | 3.9× | 2.1× |
| q3 | 1,439,548 | Yes: `LIKE '<prefix>%'` | 12,361 | 6,884 | 3,035 | 1.8× | 4.1× | 2.3× |
| q3alt | 1,875,605 | Yes: `LIKE '%<suffix>\n'` | 11,902 | 6,258 | 2,998 | 1.9× | 4.0× | 2.1× |
| lab1 | 38,611 | Yes: `IS NOT NULL` → `NOT NOT attr.tickets: *` | 2,335 | 2,114 | 74 | 1.1× | 32× | 29× |
| lab2 | 336,293 | Yes: `id = 22419` | 3,389 | 19,438 | 273 | 0.17× | 12× | 71× |
| lab3 | 1 | Yes: `substr(...) = 'log_release'` → `"log_release*"`, plus an equality | 2,348 | 83 | 54 | 28× | 44× | 1.5× |
| lab4 | 122 | Yes: equality, `NOT`, `substr` prefix | 2,341 | 289 | 111 | 8.1× | 21× | 2.6× |
| lab5 | 52,421 | Yes: equality plus `> 1679490000` | 2,323 | 2,891 | 76 | 0.80× | 31× | 38× |
| lab6 | 38,611 | Yes: two equalities | 2,323 | 2,162 | 64 | 1.1× | 36× | 34× |

- q1–q3alt run on the HDFS dataset (607 single-file archives); lab1–lab6 run the Log Archival Bench
  queries on its MongoDB dataset (65 single-file archives).
- Every Presto query pushes down to CLP: `EXPLAIN` shows the KQL query in the table scan layout and
  no separate filter.
- Spider+Rust is the fastest on every query: 3.9–44× faster than the old package and 1.5–71× faster
  than Presto.
- Spider runs of the small MongoDB queries end in one of two modes about 10 ms apart. lab1's 74 ms
  comes from a pass in which Spider+Rust landed in the slower mode in 7 of 10 runs; a follow-up
  with 20 runs per arm measured 64 ms, 1.02× against After (95% interval 0.99–1.10).
- Presto is slower than the old package on lab2 and lab5. Even with pushdown, it renders about 345
  nested columns into JSON for every returned record (`SELECT *`), while the other two return the
  stored JSON record directly.
- The old package can't go below about 2.3 s: its CLI starts two containers and polls the job status
  every 0.5 s.

## Reader optimizations

A/B per archive, each against the previous change: single-threaded, or at 16 concurrent copies of
the reader where a row says so.

| # | Change | Layer (crate) | Effect |
|---|---|---|---|
| 1 | Exact variable-dictionary lookups by length and bytes, binary search past 8 probes | format (`clp-s-format`) | lab3 0.75×, lab4 0.84×, lab5 0.86×, lab6 0.84× CPU; HDFS 1.0× |
| 2 | Prefix and suffix glob fast path | query (`clp-s-query`) | lab4 0.97× |
| 3 | One-pass logtype candidate selection with an offset bitset | search (`clp-s-search` kernel) | q1–q3alt 0.96–0.97×; filter kernel 7.9% → about 3.4% of samples |
| 4 | Filter-first lazy table-tail decode | io / table / exec | lab2 0.53× (17.1 → 9.1 GB decoded; 88.8 → 43.5 ms per archive at 8 concurrent copies); lab4 and lab5 0.93–1.0×; HDFS within noise |
| 5 | A per-thread read chunk for local-file stream reads, instead of a new zero-filled chunk per stream | io (`clp-s-io`) | Within noise at 1 and 16 copies (−1.6% to +1.0%) |
| 6 | Lazy output dictionaries: loaded once a window selects a row, so archives without a match skip them | table / exec | labzero (`id: 987654321`, no match) 0.96× single copy and 0.95× at 16 copies; others within noise |
| 7 | Retain-only filter-first decode: when the filter columns of #4 are fixed-width and less than half of the leading bytes, keep only them, decode every other byte into a 256 KiB cache-resident ring, and restart the decode on a hit | format / io / table / exec | At 16 copies: lab2 0.60× (83.2 → 50.0 ms per archive), labzero 0.61×. Single copy: labzero 0.96×, lab2 1.01× (a hit decodes its stream twice); lab4 and HDFS within noise |
| 8 | Streamed filter rows: decode the last filter column 4 windows at a time, just before the filter reads them | format / io / table / exec | At 16 copies: lab2 and labzero 0.97×; single copy 1.00× |

- **Cumulative, with Arrow output:** rows 1–4 single-threaded: q2 0.96×, q3alt 0.97×, lab2 0.53×,
  lab4 and lab5 about 0.80×. Rows 5–8, ms per archive: at 16 copies lab2 82.2 → 48.7 (0.59×) and
  labzero 84.8 → 49.1 (0.58×); single copy labzero 0.92×, lab2 0.99×, q2 1.01× and lab4 1.02×
  (unexplained, and not visible end to end).
- **Measured and not kept:**
  - mmap of local archives: 0.983×, which misses its 0.97× gate, and a truncated file would raise
    SIGBUS.
  - A vectorized eager offset check: 1.01×, because the pass is memory-bound.
  - Streaming ring decode of the HDFS message column. Decoding through a small ring is the same
    speed single-threaded but cuts the contention at 8 and 16 copies, which rows 7–8 use for
    fixed-width filter columns. For the message column it needs streaming evaluation over
    column-major tables; not built.
  - An inlined byte reader: 0.993×, within noise.
  - Transparent huge pages: no gain under contention.
  - Several archives per Spider task: at most 4% at 8 workers and nothing at 16. Every query task
    searches exactly one archive.
- **Where the time goes now:** zstd is still about 80% of the per-archive time on HDFS, almost all
  of it the message column. Cutting it needs per-column or seekable frames, which is a format change.
  On lab2 at 16 workers, reading and filtering the `id` column is about 199 of the 272 ms (about
  343 ms before rows 5–8), running the 65 tasks about 44 ms, and producing and streaming the 336k
  rows about 29 ms. The filter itself costs about 1.6 ms per archive single-threaded; most of the
  column read is the zstd decode of its stream.

## Service-side changes

- **Job completion:** the API server waits for all streaming searches' jobs with one shared poller
  every 10 ms, the query coordinator polls for jobs every 10 ms and for Spider job states every
  5 ms, and Spider's `resource_group_round_robin` scheduler dispatches every 1 ms with a queue of
  128. The client's stream now ends a median 8–9 ms after the job is marked done, against 44–47 ms
  before (p90 12–15 ms against about 97 ms).
- **Memory:** the Arrow passthrough copies messages shorter than 64 KiB out of the connection's read
  buffer. The API server's peak RSS with a 10 MB/s client at 8 workers fell from 128 to 63 MB on
  q3alt and from 58 to 54 MB on lab2. Rows 5–8 leave it unchanged (63 and 56 MB).

## End to end at 8 and 16 workers

Median ms, 8 / 16 workers. "Before" is the Arrow prototype without the optimizations, "After" is
rows 1–4 with the service changes, and Spider+Rust adds rows 5–8. After and Spider+Rust ran
interleaved in one session; the other columns come from earlier sessions, in which After measured
within 2–6% of this one. labzero (`id: 987654321`) matches nothing.

| Query | Old package (Celery + C++ CLI) | Before | After | Spider+Rust | Presto | Spider+Rust over After |
|---|---|---|---|---|---|---|
| q1 | 8,817 / 8,298 | 821 / 720 | 737 / 603 | 724 / 595 | 1,684 / 1,189 | 1.02× / 1.01× |
| q2 | 13,344 / 11,334 | 3,551 / 2,945 | 3,358 / 2,967 | 3,340 / 2,908 | 8,548 / 5,985 | 1.01× / 1.02× |
| q3 | 14,357 / 12,361 | 3,651 / 3,047 | 3,506 / 3,019 | 3,523 / 3,035 | 9,222 / 6,884 | 1.00× / 0.99× |
| q3alt | 13,891 / 11,902 | 3,747 / 2,943 | 3,573 / 2,993 | 3,538 / 2,998 | 9,010 / 6,258 | 1.01× / 1.00× |
| lab1 | 2,331 / 2,335 | 109 / 110 | 81 / 64 | 76 / 74 | 2,131 / 2,114 | 1.06× / 0.87× |
| lab2 | 3,352 / 3,389 | 922 / 823 | 430 / 406 | 374 / 273 | 18,863 / 19,438 | 1.15× / 1.49× |
| lab3 | 2,324 / 2,348 | 112 / 110 | 64 / 54 | 65 / 54 | 92 / 83 | 0.99× / 1.01× |
| lab4 | 2,312 / 2,341 | 211 / 210 | 120 / 111 | 121 / 111 | 298 / 289 | 0.99× / 1.00× |
| lab5 | 2,316 / 2,323 | 109 / 109 | 75 / 76 | 75 / 76 | 2,943 / 2,891 | 1.00× / 1.00× |
| lab6 | 2,325 / 2,323 | 110 / 110 | 80 / 65 | 76 / 64 | 2,258 / 2,162 | 1.06× / 1.01× |
| labzero | — | — | 414 / 399 | 319 / 243 | — | 1.30× / 1.65× |

- Only lab2 and labzero change: lab2 1.15× (95% interval 1.13–1.17) at 8 and 1.49× (1.43–1.52) at
  16, labzero 1.30× (1.24–1.30) and 1.65× (1.55–1.69). Every other interval includes 1.00.
- Their worker CPU drops from 3.17 to 2.69 CPU-s (lab2) and 3.04 to 2.34 (labzero) at 8, and from
  5.87 to 3.70 and 5.76 to 3.23 at 16. The gain is larger at 16 workers, where memory traffic is
  what the workers contend for, and rows 7–8 cut it.
- lab1's 0.87× at 16 is its two modes (see the summary), not a regression: its worker CPU is equal,
  and the follow-up measured 1.02×.

## Conclusions

1. Rows 1–4 and the service changes made After 1.00–1.24× faster than Before on HDFS and
   1.36–2.09× on the MongoDB queries. lab2 halved its time and worker CPU (6.39 → 3.26 CPU-s at 8
   workers), and the small MongoDB queries no longer sit on the 100 ms job-status poll grid.
2. Rows 5–8 make lab2 1.49× faster at 16 workers and 1.15× at 8, and a MongoDB query without a
   match 1.65× and 1.30×, because tables without a match no longer write their skipped columns to
   memory. Every other query is unchanged.
3. Against Presto, Spider+Rust is 2.0–2.3× faster on HDFS and 1.5–71× on the MongoDB queries at 16
   workers (2.3–2.6× and 1.4–50× at 8). Against the old package it is 3.9–4.1× faster on q2–q3alt,
   14× on q1, 12× on lab2 and 21–44× on the other MongoDB queries at 16 workers, while the old
   package spends 2.1–6.4× the worker CPU at 8.
4. HDFS is bounded by zstd decompression of the message column (about 80%). Going further needs a
   format change or more cores, not more reader tuning. On lab2, reading and filtering the `id`
   column, mostly its zstd decode, is still about 73% of the time.

## Caveats

1. "Before" times move by a full 100 ms step between passes, so the small-query confidence intervals
   are wide.
2. Presto was measured on 2026-10-26, Before and the old package on 2026-10-27, and After and
   Spider+Rust on 2026-10-30, all in the same environment. Presto ran `SELECT *` on the MongoDB
   queries, and its client parses rows inside the timed window.
3. Everything ran on one WSL2 host (i9-14900K, 32 vCPUs) that hits its CPU ceiling at 16 workers.
4. The old package silently returned short results in 2 of 12 q3 runs at 16 workers while the job
   reported SUCCEEDED; its q3 medians use the 10 exact runs.
5. The small MongoDB queries finish in two modes about 10 ms apart on every Spider arm, so one
   pass can put one arm in the slower mode more often (lab1 at 16 workers).
