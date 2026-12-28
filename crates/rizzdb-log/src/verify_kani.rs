//! Offline CBMC formal verification harnesses (`cargo kani -p rizzdb-log`).
//!
//! Verifies Family 5 (WAL/manifest state-machine transitions):
//! - `is_valid_replace_transition`, `raise_replay_from_monotone`, and `IndexTreeState` tag
//!   bijection across ALL `TableId` (`u32`), `Timestamp` (`u64`), and sequence (`u64`) values,
//! - `classify_manifest_header` classifies arbitrary header bytes cleanly without panicking and
//!   never silently treats legacy or foreign format bytes (`1..=9`, `>= 11`) as torn fallbacks.

#![allow(
    clippy::indexing_slicing,
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    clippy::arithmetic_side_effects
)]

use rizzdb_core::{TableId, Timestamp};

use crate::manifest::{
    IndexTreeState, MANIFEST_V10_MAGIC, ManifestHeaderClass, classify_manifest_header,
    is_valid_replace_transition, raise_replay_from_monotone,
};

#[kani::proof]
fn kani_manifest_component_edit_transitions_and_monotonicity() {
    let tid_a = TableId::new(kani::any());
    let tid_b = TableId::new(kani::any());
    let cur_is_lsm: Option<bool> = kani::any();
    let new_is_lsm: bool = kani::any();

    let allowed = is_valid_replace_transition(tid_a, tid_b, cur_is_lsm, new_is_lsm);
    if tid_a != tid_b {
        assert!(!allowed);
    }
    if cur_is_lsm == Some(true) {
        // An existing LSM component can NEVER be replaced wholesale.
        assert!(!allowed);
    }
    if new_is_lsm && cur_is_lsm.is_some() {
        // An LSM component can only be created via `Replace` when no entry exists yet.
        assert!(!allowed);
    }
    if tid_a == tid_b && cur_is_lsm.is_none() {
        assert!(allowed);
    }

    // `RaiseReplayFrom` is strictly monotonic and idempotent over full `u64` timestamps/sequences.
    let old_ts = Timestamp::new(kani::any());
    let new_ts = Timestamp::new(kani::any());
    let old_seq: u64 = kani::any();
    let new_seq: u64 = kani::any();
    let (ts1, seq1) = raise_replay_from_monotone(old_ts, old_seq, new_ts, new_seq);
    assert!(ts1 >= old_ts && ts1 >= new_ts);
    assert!(seq1 >= old_seq && seq1 >= new_seq);
    let (ts2, seq2) = raise_replay_from_monotone(ts1, seq1, new_ts, new_seq);
    assert_eq!((ts1, seq1), (ts2, seq2));

    // `IndexTreeState` persisted tag bijection (`1` <-> Building, `2` <-> Backfilled).
    let tag: u8 = kani::any();
    match IndexTreeState::from_tag(tag) {
        Some(st) => assert_eq!(st.tag(), tag),
        None => assert!(tag != 1 && tag != 2),
    }
}

#[kani::proof]
fn kani_manifest_decode_format_gate_never_falls_back_on_foreign_version() {
    let raw: [u8; 12] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= raw.len());
    let slice = &raw[..len];

    let class = classify_manifest_header(slice);

    if len < 8 {
        assert_eq!(class, ManifestHeaderClass::TornNoMagic);
        return;
    }

    // Current magic prefix `RZMAN\0\0` with a non-zero foreign format byte (`1..=9` or `>= 11`)
    // MUST be classified as `UnsupportedFormat`, never `TornNoMagic`.
    if slice[..7] == MANIFEST_V10_MAGIC[..7] {
        if slice[7] == 0 {
            assert_eq!(class, ManifestHeaderClass::FormatZeroCheckCrc);
        } else if slice[7] == MANIFEST_V10_MAGIC[7] {
            assert_eq!(class, ManifestHeaderClass::CurrentV10);
        } else {
            assert_eq!(class, ManifestHeaderClass::UnsupportedFormat(slice[7]));
        }
    }

    // Legacy pre-rename `NXMAN\0\0` with non-zero format byte `< 10` MUST also be refused.
    if &slice[..7] == b"NXMAN\0\0" && slice[7] != 0 && slice[7] < MANIFEST_V10_MAGIC[7] {
        assert_eq!(class, ManifestHeaderClass::UnsupportedFormat(slice[7]));
    }
}
