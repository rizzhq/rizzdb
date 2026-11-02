# 0018. WAL format 2, manifest v2 and storage I/O

- **Status:** Proposed
- **Date:** 2026-11-02
- **Phase / spec:** P1 (RFC 0001 section 8.6, questions 6 and 10)
- **Related:** amends ADR 0002, 0011, 0012

## Context

The P0 WAL leaves a known limitation (a crafted value can form a valid frame inside a torn
tail, so a database may refuse to open). Persisted representations and two authorities need a
manifest that names several components with their own replay points. Data larger than memory
needs block reads from real files.

## Decision

- **WAL format 2:** each segment header carries a random 64-bit **salt** that is mixed into
  every frame's CRC (the SQLite WAL pattern); record kinds are versioned so physical records
  could be added without a format 3. Readers accept format 1 segments.
- **Manifest v2** lists **components** (each authority and each persisted representation) with
  their files and `replay_from`. A component that fell out of WAL retention is rewritten as
  `rebuild-required` before any segment it needs is deleted. One checkpointer writes manifests
  (ADR 0012).
- **Recovery v2:** load the newest valid manifest; recover each component; replay the WAL from
  the minimum `replay_from`, applying each record only to components behind it; rebuild
  `rebuild-required` components; a WAL gap for any other component is corruption.
- **WAL retention:** a segment is deleted only when every component's `replay_from` is past it.
- **I/O:** buffered I/O through an extended `Vfs` (`read_at`, `sync_data`, directory sync) with
  a `std::fs` adapter and a decoded-block cache; `SimVfs` stays the deterministic crash model,
  plus process-kill tests on a real file system. No `mmap`; direct I/O only after measurement.
- Checkpoint frequency follows WAL volume.

## Alternatives considered

- **XOR payload masking:** same protection, per-byte cost.
- **Frame sequence numbers only:** do not stop a crafted frame.
- **Direct I/O or `mmap` first:** more work before measurement; `mmap` needs `unsafe`.

## Consequences

- The Phase 1 known limitation is closed.
- Recovery handles components at different points; tests cover every mix.
