---
id: ISS-mgeg
title: "Shared bounded rizzdb-http crate, ecosystem crate hardening, WAL O_RDONLY, DROP TABLE reclamation, and CI/Docker security"
status: planned
priority: P1
milestone: MS-0019
depends: []
split-from: ISS-xre9
created: 2026-12-09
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
