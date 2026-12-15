# ISS-pygb — pull and push pipelines, measured

Run `ms36-pipeline-1` (suite `ms36-pipeline`, commit `a5c29254`), `c3-standard-4-lssd` (4 vCPU),
data on local NVMe. The prototype is `experimental/rizzdb-pipeline-proto`; the decision is
[ADR-0078](../adr/0078-physical-execution-is-push-pipelines-of-sources.md).

## Method

- Data: the 1 000 000-row `orders` table and the `customers` table of
  `scripts/bench/compare/compare.py`, loaded by `rizzdb-sqlbench` once as a row table and once as
  a column table. The 13 queries are modelled on that suite's `scan` class.
- Variants, alternated inside each round (one unmeasured round first; 15 rounds on the column
  table, 7 on the row table); every variant's result is checked against the engine's:
  - `engine`: the current SQL path (`Database::query`);
  - `pull` / `push`: the prototype's operators in each model over the engine's column scan
    (`Reader::table_columns`), one thread;
  - `pull-mem` / `push-mem`: the same operators over batches held in memory (operator cost only);
  - `push-mem-2` / `push-mem-4`: the push pipeline on 2 and 4 threads, same operators.
- Figures are medians in milliseconds per query. Raw output: `pipeline-proto-column.txt`,
  `pipeline-proto-row.txt` of the run ([Raw output](README.md#raw-output)).

## Column table

| query | engine | pull | push | push ÷ pull | pull-mem | push-mem | push-mem-2 | push-mem-4 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| sum | 2.58 | 6.90 | 6.89 | 0.999 | 5.02 | 5.04 | 2.70 | 1.79 |
| filter 1 % | 2.60 | 4.12 | 4.09 | 0.994 | 1.11 | 1.12 | 0.72 | 0.67 |
| filter 10 % | 3.12 | 5.85 | 5.85 | 1.000 | 2.91 | 2.89 | 1.66 | 1.19 |
| filter 50 % | 5.51 | 11.58 | 11.57 | 0.999 | 8.64 | 8.62 | 4.52 | 3.09 |
| two predicates | 6.23 | 10.64 | 10.57 | 0.994 | 6.99 | 6.96 | 3.73 | 2.76 |
| text equality | 6.33 | 9.75 | 9.72 | 0.998 | 5.63 | 5.61 | 3.04 | 2.13 |
| group by 10 integers | 4.01 | 7.82 | 7.80 | 0.998 | 5.22 | 5.22 | 2.79 | 2.68 |
| group by 5 texts | 8.42 | 8.49 | 8.51 | 1.003 | 4.38 | 4.38 | 2.46 | 2.18 |
| group by 1000 texts | 9.80 | 31.90 | 31.90 | 1.000 | 26.53 | 26.59 | 18.37 | 13.66 |
| group by 100k integers | 41.52 | 26.78 | 26.69 | 0.997 | 24.68 | 25.41 | 23.49 | 27.25 |
| join to 1000 rows, group | 20.19 | 11.91 | 11.75 | 0.987 | 8.70 | 8.65 | 4.86 | 4.51 |
| join to 100k rows, group | 27.75 | 26.13 | 26.10 | 0.999 | 22.69 | 22.61 | 17.75 | 16.95 |
| filtered join | 3.14 | 4.88 | 4.86 | 0.995 | 1.61 | 1.61 | 1.23 | 1.01 |

## Row table

| query | engine | pull | push | push ÷ pull | pull-mem | push-mem | push-mem-2 | push-mem-4 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| sum | 386.3 | 386.7 | 387.1 | 1.001 | 5.16 | 5.14 | 2.79 | 2.11 |
| filter 1 % | 386.3 | 394.1 | 393.7 | 0.999 | 1.82 | 1.72 | 0.83 | 0.67 |
| filter 10 % | 390.2 | 396.1 | 395.6 | 0.999 | 3.60 | 3.49 | 1.80 | 1.31 |
| filter 50 % | 410.0 | 402.5 | 399.6 | 0.993 | 9.46 | 9.36 | 4.71 | 3.22 |
| two predicates | 400.6 | 405.1 | 404.9 | 1.000 | 7.71 | 7.60 | 3.89 | 2.87 |
| text equality | 432.6 | 448.0 | 449.8 | 1.004 | 6.26 | 6.15 | 3.12 | 2.50 |
| group by 10 integers | 389.4 | 392.8 | 392.5 | 0.999 | 5.72 | 5.68 | 2.88 | 2.76 |
| group by 5 texts | 446.5 | 445.7 | 445.8 | 1.000 | 4.72 | 4.65 | 2.53 | 2.33 |
| group by 1000 texts | 463.5 | 487.4 | 486.7 | 0.999 | 26.95 | 26.69 | 18.45 | 13.93 |
| group by 100k integers | 430.8 | 414.4 | 414.4 | 1.000 | 27.90 | 25.85 | 23.71 | 27.05 |
| join to 1000 rows, group | 410.1 | 396.0 | 395.7 | 0.999 | 8.99 | 8.96 | 4.88 | 4.58 |
| join to 100k rows, group | 433.5 | 422.6 | 422.2 | 0.999 | 23.31 | 22.63 | 17.48 | 16.66 |
| filtered join | 387.1 | 389.8 | 389.8 | 1.000 | 2.36 | 2.23 | 1.34 | 1.10 |

## Findings

- **Single-thread cost is the same in both models.** Push ÷ pull is 0.987–1.004 over the engine's
  scan on both tables, and 0.93–1.03 over in-memory batches. The interface does not decide
  single-thread speed; the kernels do.
- **The push pipeline runs on several threads with the same operators.** Scans, filters and
  low-cardinality aggregates take 0.53–0.65 of the one-thread time on 2 threads. The host has 2
  physical cores (4 vCPU), so 4 threads add little (0.35–0.60 for scans and filters).
- **High-cardinality aggregation does not scale with per-thread states merged serially**
  (`group by 100k integers`: 25.4 → 23.5 → 27.3 ms). It needs partitioned aggregation.
- **Shared reference-counted text values do not scale.** A first version of the join copied
  `Arc<str>` payload values and was slower on 2 threads than on 1; the measured version passes
  dictionary codes.
- **Against the current engine**, the prototype's operators are slower where the engine aggregates
  inside the column scan with dictionary kernels (`sum` 2.6 vs 6.9 ms, `group by 1000 texts` 9.8
  vs 31.9 ms) and faster on joins and on the 100 000-group aggregate (`join to 1000 rows` 20.2 vs
  11.9 ms, `group by 100k integers` 41.5 vs 26.8 ms). The prototype's kernels are simple; these
  differences are about kernels and scan pushdown, not about the model.
- **On the row table the scan is the whole cost** (386–488 ms in every variant against 2–28 ms for
  the operators over memory).

## Limits

- The prototype covers scan, filter, hash aggregate and inner hash join over integers, booleans
  and texts. It has no sort, limit, outer join, spill, memory accounting or cancellation.
- Parallel figures are over in-memory batches; a parallel storage scan was not built.
- `oltp-embedded`, `fts-probe` and `eshop-analytics` do not run through these operators and were
  not measured.
