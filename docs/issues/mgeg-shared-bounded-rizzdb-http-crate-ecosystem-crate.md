---
id: ISS-mgeg
title: "Shared bounded rizzdb-http crate, ecosystem crate hardening, WAL O_RDONLY, DROP TABLE reclamation, and CI/Docker security"
status: done
priority: P1
milestone: MS-0019
depends: []
split-from: ISS-xre9
created: 2026-12-09
adrs: [ADR-0041, ADR-0014]
closed: 2026-12-10
---

# ISS-mgeg — Shared bounded rizzdb-http crate, ecosystem crate hardening, WAL O_RDONLY, DROP TABLE reclamation, and CI/Docker security

## Goal

Close the remaining engine operational defects, ecosystem crate bugs, HTTP server duplication, and
CI/container security gaps identified by Fable ([findings E2, F1, F4–F6](../reviews/2026-12-09-fable.md))
and Carbon ([finding D12](../reviews/2026-12-09-carbon.md)):

1. **Extract one shared, bounded `rizzdb-http` crate (~400 LOC, zero external deps):** Replace the
   three copy-pasted HTTP/1.1 servers in `rizzdb-otel`, `rizzdb-events`, and `rizzdb-demo-shop`
   with one shared crate enforcing:
   - Capped request-line and header line lengths (no unbounded `BufReader::read_line` OOM).
   - Bounded worker pool / connection cap (no unbounded `thread::spawn` panic on `EAGAIN`).
   - Expiring keep-alive timeouts (no infinite `continue` on `TimedOut` leaking threads).
   - Explicit `400`/`501` rejection of `Transfer-Encoding` (eliminating request-smuggling shapes).
2. **Ecosystem crate correctness & safety (Carbon D12 / Fable F1, F5):**
   - `rizzdb-otel`: rewrite `OtelStore::query_logs` to push `service`, `severity_text`, and
     `fts_match` into SQL so `idx_otel_logs_svc_sev` and `idx_otel_logs_fts` are actually used
     and the silent 50,000-row truncation bug is removed.
   - `rizzdb-events`: propagate `ensure_loaded` I/O/corruption errors instead of swallowing them,
     enable background maintenance in `rizzdb-events-server`, never overwrite a failed
     `Engine::open` (e.g. `DatabaseLocked`) with `Engine::create`, and bound `AnyBucket` range
     allocations.
   - `rizzdb-demo-shop`: fix inverted slice-range panics on short paths (`GET /api/products/reviews`
     and the other affected routes), protect/disable unauthenticated `POST /api/otel/retention`,
     and bound unauthenticated write/telemetry disk growth for the 512 MiB container.
3. **Engine ops hardening (Carbon D12.1 / Fable E2):**
   - Open sealed WAL segments via `vfs.open_read` (`O_RDONLY`) in `WalReader`, recovery, and
     checkpointing to avoid 64 MiB container OverlayFS copy-up and support read-only snapshots.
   - Make `DROP TABLE` atomic with its secondary indexes and reclaim dropped table memtables,
     runs, and storage tasks instead of leaking them for the life of the process.
4. **CI & container security (Fable F6):**
   - Pin third-party GitHub Actions across `.github/workflows/*.yml` to full commit SHAs.
   - Add explicit minimal `permissions:` blocks to every workflow file.
   - Run the runtime Docker image for `rizzdb-demo-shop` as a non-root user.

When this closes: all three HTTP apps use `rizzdb-http` with negative malformed-HTTP tests,
`OtelStore::query_logs` finds errors beyond 50k newer INFO logs using indexes, `WalReader` uses
`O_RDONLY`, `DROP TABLE` reclaims resources cleanly, CI workflows and Docker are hardened, and
`ADR-0041` / `README.md` are updated.

## Outcome

- **Shared bounded `rizzdb-http` crate (`crates/rizzdb-http`, `ADR-0041` amended):** Extracted a
  zero-dependency bounded HTTP/1.1 keep-alive server (`HttpServer`, `HttpServerConfig`,
  `HttpRequest`, `HttpResponse`, `parse_query_string`, `percent_decode`) enforcing capped
  request-line (`414`) and header (`431`) reads without unbounded `BufRead::read_line`, explicit
  `501` rejection of `Transfer-Encoding`, `400` on conflicting duplicate `Content-Length`, `413`
  on oversized bodies, `max_connections` + fallible thread spawn (`503`), and expiring keep-alive
  idle/read/write deadlines. Updated `WORKSPACE_DAG` (18 crates), `tests/fixtures/deps/edges.txt`,
  `ADR-0041`, and `README.md`.
- **Ecosystem crate hardening:**
  - `rizzdb-events`: migrated `EventHttpServer` onto `rizzdb-http`, changed `EventStore::{count,
    contains, users, cohort}` to return `Result<...>` propagating `ensure_loaded` I/O/corruption
    errors and capping `AnyBucket` / cohort grids at `MAX_RANGE_BUCKETS` (`100_000`), enabled
    `Maintenance::Background { workers: 2 }` in `rizzdb-events-server`, and restricted fallback
    `Engine::create` strictly to `Error::NotADatabase`.
  - `rizzdb-otel`: migrated `OtelHttpServer` onto `rizzdb-http` and rewrote `OtelStore::query_logs`
    to push `service`, `severity_text`, and `fts_match` (or `LIKE` for punctuation-only queries)
    directly into parameterized SQL with `LIMIT (limit + 1)`, eliminating silent 50,000-row
    truncation.
  - `rizzdb-demo-shop`: migrated `DemoHttpServer` onto `rizzdb-http`, fixed all 6 inverted
    slice-range panics on short paths (`strip_prefix`/`strip_suffix`), gated `POST
    /api/otel/retention` behind `RIZZDB_ADMIN_TOKEN` (`403` when unset/mismatched), added a 60 s
    background OTel retention sweeper, capped OTLP `/v1/*` bodies at `128 KiB` (`413`), and capped
    `/api/events/track` and review title/body lengths (`400`).
- **Engine ops hardening:**
  - `rizzdb-log`: switched all 6 read-only WAL/report open sites (`WalReader::read_next`,
    `WalReader::count_remaining_frames`, `previous_salt`, `checkpoint::holds_data`,
    `recovery::replay_bytes`, `recovery::read_reports`) from `vfs.open` to `vfs.open_read`
    (`O_RDONLY`), proven with a `ReadOnlyOpenVfs` test.
  - `rizzdb-txn` + `rizzdb-log`: made `EngineInner::drop_table` atomic with all live indexes in
    one drained `CommitSection` and single WAL sync, added MVCC-horizon-safe
    `reap_dropped_tables()` + `remove_storage_task()` (called from `drop_table`, `truncate_table`,
    `gc`, and `capture_checkpoint`), updated checkpoint capture/no-op check and recovery
    (`check_entries`, `ReplayTarget::drop_table`, `EngineReplay::drop_index`/`drop_table`,
    `open::from_parts`) so dropped tables emit `EditOp::RemoveTable` and delete retired `.run`
    files once unpinned, and guarded concurrent background index builders against dropped tables.
- **CI & container security:** Pinned all 9 GitHub Actions across all 9 `.github/workflows/*.yml`
  files to full 40-char commit SHAs, added explicit top-level `permissions: contents: read` to all
  7 workflow files lacking them, and hardened `crates/rizzdb-demo-shop/Dockerfile` to run as
  non-root `USER rizzdb` (UID 10001).
- **Verification:** `scripts/check-closeout.py --fast` (1,518/1,518 CI nextest tests, `fmt`,
  `clippy --all-targets`, `clippy --lib --bins`, `xtask check-disallowed`, `records check`,
  `cargo doc --workspace --no-deps`, `--no-default-features`, doctests) and
  `scripts/check-scripts.py` all passed.

