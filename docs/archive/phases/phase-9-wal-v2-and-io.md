# Phase 9 — WAL format 2 and the extended file interface

- **Status:** Implemented (2026-11-02; approved 2026-11-02, agent judgment; P1 delegated by the user 2026-11-02)
- **Plan section:** [P1 plan](../p1-plan.md), Phase 9
- **ADRs:** 0018 (WAL format 2 and storage I/O parts; accepted with this spec), 0011 (amended:
  random source)

## Goal and exit criteria

Close the Phase 1 known limitation (a crafted value forming a valid frame inside a torn tail)
with salted frame checksums, make record kinds versioned, and give the file interface what
paged storage needs: block reads, data-only syncs and a random source, on `SimVfs` and on a
real directory.

1. A database writes WAL format 2 only; format 1 segments (P0 databases) still open and replay.
2. `wal::tests::embedded_frame_in_torn_tail_is_reported_as_corruption` becomes a test that the
   database **recovers**: a frame built with another salt and embedded in user data is not
   valid in the segment. (A crafted frame is still valid with probability 2^-32 per torn tail
   for an attacker who cannot read the WAL: the salt enters through a 32-bit CRC.)
3. Salts are deterministic per seed on `SimVfs`, and a new segment never reuses the previous
   segment's salt (redrawn on equality), including the segment recovery recreates.
4. `Vfs` offers `read_at`, `sync_data` and `random_u64`; both implementations pass one shared
   contract test.
5. A process-kill test on a real temporary directory: a child process commits in a loop and is
   killed with `SIGKILL` at a random moment; after reopening, every commit the child reported
   as acknowledged is present and the state equals a model at the recovered timestamp. 20
   iterations pass.
6. The crash loop (20/20) and all existing tests pass.

## Scope

**In:** segment header and frame format 2, payload `kind_version`, reader compatibility,
`Vfs` extensions, the `std::fs` adapter changes, the process-kill test.

**Out:** manifest v2, components and recovery v2 (Phase 13); retention across components
(Phase 14); a block cache (Phase 13, when runs exist).

## Design

### Segment header

| Bytes | Format 1 | Format 2 |
| --- | --- | --- |
| 0..7 | `NXWAL\0\0` | `NXWAL\0\0` |
| 7 | `\x01` | `\x02` |
| 8..16 | `first_commit_ts` | `first_commit_ts` |
| 16..24 | — | `salt: u64` (little-endian) |
| 24..28 | — | `header_crc: u32` = crc32c of bytes 0..24 |

Header length is 16 (format 1) or 28 (format 2) bytes by the format byte.

- **Invalid header** (too short, unknown format byte, or a format 2 `header_crc` mismatch): in
  the **last** segment it is a torn empty segment only if every byte after the header area is
  zero (the writer syncs the header before appending any frame, so a torn header cannot be
  followed by data); otherwise, and in any other segment, it is `WalCorrupted`. This keeps a
  corrupted salt from silently turning acknowledged commits into a "torn tail".
- A format 1 segment after a format 2 segment is `WalCorrupted`.
- **Corrupted format byte:** format 1 headers have no CRC, so a format 2 header whose byte 7 was
  corrupted to `\x01` would parse as format 1 and fail every (unsalted) frame CRC. A header
  with byte 7 = 1 whose first 28 bytes carry a valid `header_crc` when byte 7 is read as 2 is
  `WalCorrupted` (a genuine format 1 segment matches by a 2^-32 chance).
- Everything that looks for frames parses the header first: `read_wal`, the torn-tail check and
  `checkpoint.rs`'s `holds_data` / `wal::segment_holds_data`, which take the format and salt
  from the header. For `holds_data` (a directory without a manifest), an invalid header that
  is not a torn empty segment (a non-zero byte after the header area) and a corrupted format
  byte both count as holding data, conservatively and consistent with `read_wal`, so `open`
  reports `ManifestMissing` and `create` refuses the directory instead of bootstrapping the
  segment away.
- **Downgrade:** a P0 binary would read a format 2 last segment as torn and drop its commits.
  P1 databases are documented as unsupported by P0 binaries (P1 release note in
  `docs/p1-plan.md`).

### Frame

`len: u32 | crc: u32 | payload` in both formats.

- Format 1: `crc = crc32c(len_le ‖ payload)` (unchanged).
- Format 2: `crc = crc32c(salt_le ‖ len_le ‖ payload)`.

The torn-tail check (`valid_frame_after`) uses the segment's salt. Its cheap pre-filter uses
per-format offsets: payload byte 0 is the format version (1 or 2, equal to the segment's), byte
1 a known kind; format 1: `commit_ts` at payload offset 2, minimum payload 10 bytes; format 2:
byte 2 a known `kind_version`, `commit_ts` at offset 3, minimum payload 11 bytes.

### Payload

Format 2 payload: `format_version: u8 = 2`, `kind: u8`, `kind_version: u8 = 1`, fields as in
format 1. `decode_record(payload, expected_format)` is called by `frame_at` with the segment's
format and rejects a payload of the other format (a frame that fails decoding is invalid, as
today); an unknown `kind_version` is a decode error.

### Writer and reader

- `WalWriter` creates format 2 segments; each new segment draws its salt from
  `Vfs::random_u64()`.
- `read_wal` reads segments of either format in order; the dense-timestamp and header rules
  are unchanged. A database that was written in format 1 continues in format 2 from its next
  segment (recovery always creates a fresh segment, Phase 1 step 4).

### File interface (`rizzdb-log::vfs`)

```rust
pub trait Vfs: Send + Sync {
    // existing: create, open, list, rename, remove, sync_dir
    /// 64 random bits (salts). `SimVfs`: from its seeded RNG; `StdVfs`: from the OS.
    fn random_u64(&self) -> u64;
}
pub trait VfsFile: Send {
    // existing: len, read_all, append, sync
    /// `len` bytes at `offset` of the current content (short if past the end).
    fn read_at(&self, offset: u64, len: usize) -> Result<Vec<u8>>;
    /// Makes the content durable without forcing unrelated metadata (`fdatasync`); the
    /// length of appended data is included.
    fn sync_data(&mut self) -> Result<()>;
}
```

- `read_at` contract: `offset > len` returns an empty vector, not an error; the allocation is
  bounded by the bytes actually available.
- `SimVfs`: `read_at` reads the current content, lost bytes included (like `read_all`);
  `sync_data` behaves like `sync` (the model has no separate metadata). Both count as
  operations and go through halts, `fail_syncs`, `fail_syncs_matching` and lost-byte handling
  exactly like `sync` and `read_all`. `random_u64` draws from a **separate** ChaCha stream
  derived from the seed (and re-derived after a crash), so salts never shift fault decisions;
  it is not an operation for halts or faults.
- `StdVfs` is **Unix-only** (it already relies on opening directories for `sync_dir`):
  `read_at` via `std::os::unix::fs::FileExt::read_at`; `sync_data` = `File::sync_data`;
  `random_u64` from `rand::random` (OS-seeded). `rand::random`, `rand::rng`,
  `rand::random_range`, `rand::random_bool`, `rand::random_iter`, `rand::thread_rng` and
  `rand::SeedableRng::from_os_rng` join clippy's `disallowed-methods` and `rand::rngs::OsRng`
  its `disallowed-types` (ADR-0011), allowed only in `StdVfs`; `scripts/check-disallowed.sh`
  counts both lints.
- The WAL writer uses `sync_data` for appends.

### Process-kill test

An integration test in `rizzdb-txn` re-executes its own test binary as a child (an environment
variable selects the child role):

- the parent re-executes the test binary with `--exact <test name>` and a role environment
  variable (this works under nextest and `cargo test`);
- the child opens (or creates) an engine on `StdVfs` in the database directory with a small
  WAL segment size and a checkpoint every few commits, so kills land in appends, rollovers and
  checkpoints; it commits single-row updates from a deterministic workload (seeded) and, after
  each `commit()` returns `Ok`, appends the 8-byte commit timestamp to an "acknowledged" file
  **outside** the database directory (bootstrap removes files inside it). No `sync_data` is
  needed: `SIGKILL` keeps the page cache. A partial last entry is ignored;
- the parent waits for the first acknowledgement (readiness), then kills with `SIGKILL` after
  a random delay, reopens the database and checks: every acknowledged timestamp is at or below
  the recovered `visible_ts`; `visible_ts` does not exceed the number of commits the child
  started (plus the one consumed by `create_table`); the state equals the model replayed from
  the same seed up to `visible_ts`;
- 20 iterations on **the same database**, each continuing where the previous one recovered;
  all 20 required, total time capped at 120 s (reaching the cap fails); `RIZZDB_SEED` reproduces the workload and delays, not the exact
  kill point; the delay and `visible_ts` are logged;
- Unix only (`#[cfg(unix)]`).

This does not model power loss (that is `SimVfs`'s job); it checks real `fsync`, `rename` and
directory semantics.

## Test plan

- Codec: format 1 and format 2 payloads round-trip; unknown `kind_version` rejected; a payload
  of the wrong format for its segment rejected (both directions); decoder fuzz property
  extended to format 2.
- Header: a flipped salt bit with frames after it is `WalCorrupted`, not a torn tail; a torn
  header followed by zeros is a torn empty segment; `holds_data` uses the header's salt; a
  format byte corrupted to 1 is `WalCorrupted`; an invalid header with data after it holds
  data (`open` without a manifest is `ManifestMissing`, `create` refuses).
- Pre-filter offsets tested for each format.
- WAL: format 2 header and frame layout; salt mixed into the CRC (a frame copied into another
  segment is invalid); embedded frame recovers (exit criterion 2); torn format 2 headers;
  mixed format 1 then format 2 segments replay (exit criterion 1, with format 1 segments
  written by a test-only format 1 writer kept from the P0 code).
- `Vfs` contract test run on `SimVfs` and on `StdVfs` in a temporary directory (exit
  criterion 4); `SimVfs` crash model covers `sync_data`.
- Salt determinism (exit criterion 3).
- Process-kill test (exit criterion 5); crash loop (exit criterion 6).

## Open questions

None. Decided by agent judgment (P1 delegated by the user, 2026-11-02):

1. `rand::random` for real salts (already a workspace dependency) instead of a new
   `getrandom` dependency.
2. Payload `format_version` 2 with a `kind_version` byte, rather than a separate version per
   kind table.
3. The process-kill test re-executes the test binary instead of adding a helper binary crate.
4. A header checksum in format 2 (review finding 1), and `StdVfs` declared Unix-only.

## Work items

Status: `Pending` → `Implemented` → `Reviewed`. Commits carry the trailer `Work-Item: phase-9/<#>`.

| # | Item | Acceptance criteria | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- |
| 1 | `Vfs::random_u64` (separate stream), `VfsFile::read_at` and `sync_data` on both implementations incl. fault handling; contract test; clippy disallowed methods | Exit criterion 4 | — | Reviewed | b4d970a, 0c56b54 |
| 2a | Format 2 header with CRC, header rules, `holds_data`/`has_valid_frame`, salted `frame_at`, per-format pre-filter | Exit criteria 2, 3 | 1 | Reviewed | 0eb0ad5..34aee74, fb8b788 |
| 2b | Payload `kind_version`, `decode_record(.., expected_format)`, mixed-format rules, test-only format 1 writer | Exit criteria 1, 6 | 2a | Reviewed | 5f9ca23 |
| 3 | Process-kill test | Exit criterion 5 | 2b | Reviewed | 004a448, a13c6e1 |

## Implementation notes

- Item 1, decided by agent judgment (delegated 2026-11-02): `rizzdb_model::seed::history_seeds`
  keeps `rand::random` for the random master seed under a local
  `#[allow(clippy::disallowed_methods)]`. It is test infrastructure, not engine code, and the
  seed is printed with every failure, so it does not weaken determinism; the lint still keeps
  OS randomness out of engine code outside `StdVfs`.
- Item 1, decided by agent judgment (delegated 2026-11-02): `SimVfs`'s `random_u64` stream is
  ChaCha8 seeded with the same seed as the fault RNG on stream 1; after a crash it is
  re-derived from the crash seed the same way. The contract test lives in
  `crates/rizzdb-log/tests/vfs_contract.rs`. The segment header is still synced with `sync`
  (it creates the file); appends use `sync_data`.
- Item 2a, decided by agent judgment (delegated 2026-11-02): the format 2 payload encoding
  (`kind_version` byte) lands with 2a, because the format 2 pre-filter reads it and 2a's writer
  already writes format 2 segments; 2b adds `decode_record(.., expected_format)`, the
  mixed-format rules and the format 1 test writer.
- Item 2a, decided by agent judgment (delegated 2026-11-02): the "header area" of the torn
  header rule is 16 bytes when byte 7 says format 1 and 28 bytes otherwise (format 2, an
  unknown or a missing format byte). Frames are built after a rollover decision, so their CRC
  carries the salt of the segment they go into.
- Item 2a, decided by agent judgment (delegated 2026-11-02): `WalWriter::create` (used by
  `Durable::create` and by recovery) finds the previous salt by reading the header (`read_at`)
  of the newest earlier segment with a valid header; a format 1 predecessor has no salt to
  avoid. Because recovery recreates its empty segment with a fresh salt, the idempotency checks
  in `rizzdb-log`'s `recovery.rs` and `crash.rs` compare a header-only segment without its salt
  and header CRC. The extra operations moved `SimVfs` halt points, so the Phase 7 CI crash
  loop (`rizzdb-bench/tests/crash_loop.rs`) uses seed 19 instead of 11 to keep covering both
  recovery outcomes.
- Item 2b, decided by agent judgment (delegated 2026-11-02): the format 1 test writer is
  `write_format_1` in `wal.rs`'s tests, on top of the crate-private `encode_record_as(..,
  FORMAT_1)` (engine code only calls `encode_record`, which writes format 2). The "format 1
  after format 2" rule applies to segments `read_wal` reads; segments it skips as covered by the
  checkpoint are not opened, as before.
- Item 2b: the 20-iteration crash loop (`rizzdb-experiment crash`, seed 1) passed 20/20 after
  2b (17 recoveries at `A`, 3 at `A + 1`, 32 checkpoints).
- Item 3, decided by agent judgment (delegated 2026-11-02): `crates/rizzdb-txn/tests/
  process_kill.rs`. The workload is a function of the commit timestamp (the commit at `ts`
  upserts key `splitmix64(seed ^ ts) % 64` to value `ts`), so the child continues from any
  recovered `visible_ts` and the model at `visible_ts` is a replay of that function. "Commits
  the child started" is a second file outside the database directory to which the child
  appends each timestamp before calling `commit()`; the bound is the largest complete entry
  (or the previous `visible_ts`). Segment size 1 KiB, a checkpoint every 7 commits, kill delay
  uniform in 0–150 ms after readiness. All 20 iterations are required; the time cap is 120 s
  and reaching it fails the test (agent judgment, delegated 2026-11-02, after review finding
  4; a normal run takes about 2 s). The child is held by a guard that kills and reaps it on
  drop, so a failing parent does not leak it. The harness's own files use
  `std::fs` under a file-level `#[allow(clippy::disallowed_methods)]`.

## Review log

| Item | Source | Finding (file:line) | Resolution |
| --- | --- | --- | --- |
| spec | agent review 1 | 1 (high) unprotected salt turns corruption into a torn tail | `header_crc`; torn header only if zeros follow |
| spec | agent review 1 | 2 (high) `has_valid_frame` and the torn-header branch need the salt | Header parsed first everywhere |
| spec | agent review 1 | 3 (high) pre-filter offsets differ in format 2 | Per-format offsets pinned and tested |
| spec | agent review 1 | 4 mismatch check owner; format 1 after format 2 | `decode_record(.., expected_format)`; corruption |
| spec | agent review 1 | 5 "closed" overstated (32-bit CRC) | Reworded: 2^-32 without read access; test uses another salt |
| spec | agent review 1 | 6 salts from the fault RNG; new ops' fault handling | Separate stream; `read_at`/`sync_data` as operations |
| spec | agent review 1 | 7 non-Unix fallback wrong; `sync_dir` on Windows | `StdVfs` Unix-only |
| spec | agent review 1 | 8 process-kill test underspecified | Readiness, ack file outside, model definition, small segments, same database, `--exact`, 30 s cap |
| spec | agent review 1 | 9 downgrade drops commits | Documented as unsupported |
| spec | agent review 1 | 10 `rand::random` not linted | Disallowed methods updated |
| spec | agent review 1 | 11 "differ" not guaranteed | Redraw on equality, recovery segment covered |
| spec | agent review 1 | 12 `read_at` edge cases | Contract pinned and tested |
| 2a | agent code review | 1 (medium) a format 2 header with byte 7 corrupted to `\x01` parses as format 1; frames fail the unsalted CRC and acknowledged commits become a torn tail (`wal.rs:74-93`, `:289`, `:324`) | fb8b788: byte 7 = 1 with a valid format 2 `header_crc` (byte 7 read as 2) is `WalCorrupted`, also in `segment_holds_data`; tests with frames and header-only |
| 2a | agent code review | 2 (medium/low) `has_valid_frame` is false for any invalid header, so `open` without a manifest says `NotADatabase` and `create` can bootstrap a segment away (`wal.rs:164-167`, `checkpoint.rs:271-283`) | fb8b788: renamed `segment_holds_data`; a non-torn invalid header holds data; unit test and `open` → `ManifestMissing` / `create` → `DatabaseExists` test; spec header bullet updated |
| 3 | agent code review | 3 (low) the child leaks when the parent panics before the kill (`process_kill.rs:203-218`) | a13c6e1: `ChildGuard` kills and waits on drop |
| 3 | agent code review | 4 (low) the test passes with 5 iterations against exit criterion 5's 20 (`process_kill.rs:185, 259`) | a13c6e1: all 20 required; cap 120 s, reaching it fails (agent judgment); Implementation notes updated |
| 1 | agent code review | 5 (low) the `rand` lint misses other OS-randomness entry points (`clippy.toml:19-20`) | 0c56b54: `random_range`, `random_bool`, `random_iter`, `thread_rng`, `SeedableRng::from_os_rng` disallowed, `rngs::OsRng` a disallowed type; fixture and `check-disallowed.sh` count both lints |
| spec | agent code review | 6 (low, docs) ADR-0018 still says a torn or missing last header is a torn empty segment "as in format 1" | fb8b788: ADR-0018 states the header CRC rule, zeros-only torn headers in the last segment, the corrupted format byte check and `holds_data` |

## Retro

- Both medium findings were header-parsing paths the spec described by their happy case: a
  check that "parses the header first" also needs a rule for every way the header can be
  invalid, at every caller (`read_wal`, `holds_data`, `bootstrap`). Format specs should list the
  invalid-input outcomes per caller, and the test plan should name one test per outcome.
- Format fields without their own checksum (format 1's format byte) can be corrupted into a
  valid older format. When a format adds a checksum, the spec should state how a downgraded
  header is detected.
- An exit criterion with a count ("20 iterations") must not be weakened by a timing escape
  hatch in the test; a cap that fails is the default, and any relaxation is an explicit spec
  decision.
- A lint that keeps a category out (OS randomness) should list the whole API surface of the
  dependency version in `Cargo.lock`, checked against its source, not just the functions the
  code uses today.
