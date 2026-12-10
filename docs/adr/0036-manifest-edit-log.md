---
id: ADR-0036
title: "The manifest as an edit log"
status: accepted
created: 2026-11-22
note: "(Phase 26a); amended in Phase 29a (a manifest of format 1–7 or above 8 is `UnsupportedFormat`, never a fallback; byte 0 keeps the CRC-first rule)"
issues: [ISS-0043]
---

# ADR-0036 — The manifest as an edit log

- **Status:** Accepted (2026-11-22, with the Phase 26 spec; revised after the Phase 26 spec's review rounds 1–3, 2026-11-22)
- **Audit (2026-11-26):** checked against the code and later ADRs: the Decision matches the code (decisions 4–6 were not traced line by line).
- **Amended:** 2026-11-26, Phase 29a: a manifest of format 1–7 or above 8 is
  `UnsupportedFormat` on its magic alone, never a fallback or a leftover; format byte 0 keeps
  the CRC-first rule (decisions 4 and 7; [Amendments](#amendments)).
- **Date:** 2026-11-22
- **Phase / spec:** [phase-26-operations-base](../archive/phases/phase-26-operations-base.md) (Phase 26a)
- **Related:** amends ADR-0012 ("Manifest") and ADR-0018 ("Manifest v2 and components", the
  install order) on acceptance; ADR-0019 (the manifest mutex, rank 6); ADR-0040 (backups write a
  snapshot); README invariants 3 and 6; architecture review P9

## Context

Every install today (a flush, a compaction, a trivial move, a GC rewrite, a backfill, a lease
extension, a checkpoint) writes a new `MANIFEST-<n+1>` holding the whole database
(`crates/rizzdb-log/src/checkpoint.rs:503-567`, `:635-669`):
- it lists the directory (`:504`), and that one listing numbers the file (`:621-629`) and checks
  that each new file exists (`:551-554`);
- it encodes every table entry and every run reference (`:639`);
- it creates the file, then `sync` and `sync_dir` (`:641-645`);
- its callers clone the whole manifest to build `next` (`crates/rizzdb-txn/src/lsm.rs:2208`,
  `checkpoint_capture.rs:478`).

Each cleanup lists the directory again (`:693`, `:748`). All of it runs under the one manifest
mutex that serializes every table's flushes and compactions. The cost per install is O(total
runs) bytes and O(directory) listing, and it grows with the database, not with the change. At
50 M order lines (≈ 1 200 runs), an install writes about 100 KB to record a flush of one run.

ADR-0012 chose "a new file per manifest, highest valid number wins", which made torn writes
trivially safe. The `ComponentEdit` type (`manifest.rs:1229`) already describes each install as
a change of one entry, because flushes and checkpoints race on the same entry.

## Decision

1. **A manifest file is a snapshot followed by edits.** `MANIFEST-<n>` (format v8, generation C)
   starts with a snapshot frame: the v8 magic, a random salt, format 2's body and a CRC32C. Edit
   frames follow, each `salt ‖ seq ‖ len ‖ crc32c ‖ payload`, with `seq` counting from 1. A
   payload is one `ManifestEdit`: a list of ops (`Checkpoint`, `Table` with a `ComponentEdit`,
   `RemoveTable`, `Derived`, `NextFileId`) that apply together or not at all.
   - **Apply semantics are part of the format.** Payload version 1 means today's rules
     (`manifest.rs:1229-1295`):
     - `Replace` sets the entry;
     - `RaiseReplayFrom` takes the maximum of `replay_from` and of `next_sequence`;
     - `AddL0Runs` skips runs the entry already names, puts the others at the front of level 0
       oldest first, and moves `replay_from`, `next_sequence` and `live_bytes` only when `ts`
       is at or above `replay_from` (below it every run must be skipped);
     - `InstallBackfill` makes the runs the index tree's last level and its state `Backfilled`;
     - `ApplyLevelEdit` removes and adds runs at the named levels, and a stale removal is an
       error.

     Goldens pin each op's result on fixed base entries. Changing any rule bumps the payload
     version, and the old version is refused like any old format.
2. **An install appends.** Under the manifest mutex the checkpointer validates the edit against
   the in-memory manifest, appends its frame, calls `sync_data`, and only then applies it. An
   install lists nothing, encodes only the edit and syncs no directory. New files are checked by
   opening each one and comparing its length. The "referenced once" and "same reference" rules
   use an in-memory index of referenced files.
3. **Rolls by volume.** A new file with a fresh snapshot is written:
   - when the current file's edit bytes reach `max(manifest_roll_min, snapshot bytes)` (1 MiB;
     tiny 4 KiB), so the bytes written per install are amortized at most twice the edit's;
   - when the next frame would take the file above `MAX_MANIFEST_LEN` (64 MiB). Above a 32 MiB
     snapshot this cap, not the volume rule, sets the rolls;
   - on the first install after an open, so a process never appends after another's tear;
   - after a failed append or sync.

   A roll creates the file, writes the snapshot including the triggering edit, then `sync` and
   `sync_dir`. The file numbers come from a counter seeded by recovery's listing.
4. **Recovery.**
   - Recovery chooses the highest-numbered file whose snapshot frame is complete and CRC-valid,
     as in ADR-0012. A CRC-valid snapshot that fails `decode_checked` is `CheckpointCorrupted`,
     not a fallback.
   - It applies the edits in order. The first short or CRC-invalid frame ends the log.
   - The rest of the file is searched for the salt. A CRC-valid frame with a higher `seq` after
     the tear is `CheckpointCorrupted` (a hole, not a tear).
   - A CRC-valid frame that does not decode or apply is `CheckpointCorrupted`, with **no
     fallback** to an older file, whose files cleanup may have deleted.
   - The resulting manifest must pass every structural rule of `decode_checked`.
5. **Failure of a roll or an append.** Any failed roll closes the current log, even though the
   old file is intact. The failed file may survive CRC-valid if its remove failed too, and a
   later append to the old file would then be hidden from a recovery that chooses the higher
   number. The next install rolls above every attempted number.
   - The failed attempts' names count as known manifests, so cleanup removes a surviving stale
     one after a later roll succeeds.
   - If a failed roll's remove and directory sync succeeded, deletions are not suspended. If they
     failed, the roll's files are stranded and deletions are suspended until a roll succeeds.
     With a full disk they stay suspended (a known limit).

   After a failed append, the frame may be durable or not. The checkpointer closes the file
   for appends and strands the edit's new files (never deleted by this process). It suspends
   deletions until the next successful install, and rolls at the next install. Both states a
   restart can see are consistent, because nothing the edit removed was deleted.
6. **Cleanup without listing, manifests first.**
   - Superseded manifests are removed, and the directory synced, before any retired file or WAL
     segment is removed. While an older manifest can still be chosen, nothing it references is
     gone.
   - Retired files are queued as `(id, kind)`. After a failed remove, `Vfs::exists` replaces the
     listing.
   - Older manifests are those this process knows of (recovery's listing and its own rolls).
   - WAL segments come from the WAL writer's in-memory segment list.
   - P0 checkpoints and temporary files are removed only by recovery.
   - Listing remains in recovery, in backup (ADR-0040), and on error paths.
7. **Generation C.** A v7 manifest is refused with `Unsupported` naming Phase 26, and nothing is
   deleted (decision D2, no migration). The WAL, record payload, run and index formats are
   unchanged.

## Alternatives considered

- **Keep whole manifests and drop only the listing.** This fixes the listing but leaves O(total
  runs) bytes and an `fsync` plus a directory sync per install.
- **A `CURRENT` pointer file (LevelDB `db/filename.cc:123-139`).** It is one more file and one more
  rename per roll. "Highest valid number" already selects the file.
- **Diffs computed by the checkpointer** from `current` and `next`. Callers would stay unchanged,
  but a flush would log its table's whole entry, which is O(table runs).
- **Fall back to an older manifest on an invalid edit**, as today for an invalid newest file.
  After a roll the older files are deleted, so the fallback would lose acknowledged edits, whose
  WAL may also be gone. Refusing is the only safe answer.
- **Log resolved effects** (the entry after each edit) instead of edits with fixed apply rules.
  This is format-stable, but a flush would log its table's whole entry, O(table runs).
- **Append to the recovered file.** This saves one snapshot per open, but appending after bytes a
  crash may have torn needs the hole rule to reason about two writers. LevelDB reuses a log only
  under a size limit and an option (`ReuseManifest`, `db/version_set.cc:994-1023`).

## Consequences

- An install's I/O is one `sync_data` of a small frame. The manifest mutex's hold no longer grows
  with the database, and write amplification at low rates no longer pays for whole manifests.
- Recovery reads a snapshot plus at most about one snapshot's worth of edits.
- Recovery gains a new failure class (an invalid edit inside a valid file). It is reported, never
  repaired, and the crash loop and the fault tests must cover it.
- The test fixtures move one generation (≈ 200 mechanical lines).
- Revisit if a future manifest needs a second writer (replication, P3): one writer per file is
  assumed throughout.

## Amendments

### 2026-11-26, Phase 29a

One typed error replaces per-version recognition ([Phase 29a
spec](../archive/phases/phase-29a-deletion.md), "Format check"; decision-log row 86). A file whose first
seven bytes are the manifest magic and whose format byte (byte 7) is 1 to 7 or above 8 is
refused with `Error::UnsupportedFormat { kind: FormatKind::Manifest, found, expected: 8 }` on
the magic alone, with no CRC check, older and newer alike (`ManifestV2::decode_outcome`,
`ManifestDecode::Unsupported` carrying the error). The new rule: **an older manifest magic 1–7
is never a fallback and never a leftover.** Before, a CRC-invalid file of formats 1–7 was a
torn file, so decision 4's recovery fell back to an older manifest and `Engine::create` could
delete it. A torn write of format 8 cannot produce a non-zero wrong format byte.

**Format byte 0 keeps the rule of before** (the CRC over the whole file first, as formats 0–7
had): a mismatch is a torn file, which recovery falls back past and `create` treats as a
leftover as before; only a CRC-valid file is `UnsupportedFormat { found: 0 }`. The magic's own
bytes 5 and 6 are zero, so a manifest whose first bytes were written and whose rest reads as
zeros (a crash that tore it inside its first sector) has the magic prefix with byte 7 = 0;
refusing it on the magic alone would leave the database unopenable although an older valid
manifest exists (contract change of 2026-11-26, from the `ultra` review of the phase's items
2–3). `bootstrap` returns `DatabaseExists` for `found < 8` and the error for `found > 8`.

What no longer holds:

- Decision 4: "the highest-numbered file whose snapshot frame is complete and CRC-valid" is
  chosen among files of format 8; a higher-numbered file of format byte 1–7 or above 8, or a
  CRC-valid one of format byte 0, refuses recovery instead of being skipped.
- Decision 7: a v7 manifest is not refused with `Unsupported` naming Phase 26; it is
  `UnsupportedFormat { found: 7 }` like every other format byte. `AnyManifest`, the format 1
  `Manifest` struct, the magics of formats 1–7 and their reason strings are gone.
- A CRC-valid format 8 snapshot with an entry, edit payload version or op of a newer binary is
  still `Error::Unsupported` ("written by a newer binary"), unchanged.

### 2026-11-26, Phase 29b

- `manifest.rs` is split by ownership: `ComponentEdit` (the Context's `manifest.rs:1229` and decision 1's `manifest.rs:1229-1295`) is in `crates/rizzdb-log/src/manifest/component_edit.rs`, unchanged ([Phase 29b spec](../archive/phases/phase-29b-crate-boundaries.md), M6).
- `rizzdb-txn`'s `lsm.rs` is split by ownership: the install that built `next` (the Context's `crates/rizzdb-txn/src/lsm.rs:2208`) is `LsmAuthority::install_edit` in `crates/rizzdb-txn/src/lsm/durable.rs`, unchanged ([Phase 29b spec](../archive/phases/phase-29b-crate-boundaries.md), M6).

### 2026-12-10, ISS-0043

- **Changed (decisions 2, 3, and 5 — hard 64 MiB snapshot cap enforced before disk writes):**
  - `ManifestV2::encoded_len(&self) -> usize` computes the exact v8 snapshot frame byte length in `O(entries + runs)` without allocating a snapshot buffer (`debug_assert_eq!` against `serialize` in `ManifestV2::encode`, which also rejects `> MAX_MANIFEST_LEN` before allocating).
  - `Checkpointer::install_edit` and `Checkpointer::install` check `next.encoded_len() <= max_manifest_len` (default `MAX_MANIFEST_LEN = 64 MiB`) **before** appending any edit frame or rolling to a new manifest file. If an edit would push the resulting snapshot past `64 MiB`, `current` is restored in memory, nothing is written to disk, the open manifest edit log stays healthy and rollable, and `Error::Unsupported` is returned (preventing an appended edit from creating an unrollable durable state or misreporting size overflow as `CheckpointCorrupted`). Shrinking edits (such as compactions merging runs or `RemoveTable`) continue to succeed and roll cleanly.
