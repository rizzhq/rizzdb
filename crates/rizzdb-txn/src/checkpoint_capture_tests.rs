//! The install's derived-entry rules on their own: mismatches between the capture and the
//! current manifest, and files this attempt did not create (testing `checkpoint_capture.rs`).

use std::collections::{BTreeMap, BTreeSet};

use rizzdb_core::{IndexId, Timestamp};
use rizzdb_log::files::{FileId, FileRef};
use rizzdb_log::manifest::{DerivedEntry, DerivedState, ManifestV2, RepKey, SystemEntry};

use crate::checkpoint_capture::{check_derived_file, derived_entry};
use rizzdb_index::persist::{CapturedRep, PersistState, RepCapture};

/// A second index used alongside `KI` to exercise multi-representation rules.
const KP: RepKey = RepKey::Index(IndexId::new(1));
const KI: RepKey = RepKey::Index(IndexId::ZERO);

fn file(id: u32) -> FileRef {
    FileRef {
        id: FileId(u64::from(id)),
        len: 100 + u64::from(id),
        footer_crc: id,
    }
}

fn entry(replay_from: u64, id: u32) -> DerivedState {
    DerivedState::Persisted(DerivedEntry {
        replay_from: Timestamp::new(replay_from),
        file: file(id),
    })
}

/// A manifest at 10 whose derived entries are `derived`.
fn manifest(derived: &[(RepKey, DerivedState)]) -> ManifestV2 {
    ManifestV2 {
        n: 3,
        checkpoint_ts: Timestamp::new(10),
        next_file_id: FileId(100),
        system: SystemEntry {
            replay_from: Timestamp::new(10),
            file: Some(file(1)),
        },
        tables: BTreeMap::new(),
        derived: derived.iter().copied().collect(),
        index_segments: BTreeMap::new(),
    }
}

/// What a capture decided for `key`, having read an entry at `read` (0: none).
fn captured(key: RepKey, decision: RepCapture, read: u64) -> CapturedRep {
    CapturedRep {
        key,
        decision,
        epoch: 1,
        persisted: PersistState {
            replay_from: Timestamp::new(read),
            file_bytes: 0,
            replay_wal: 0,
            epoch: 1,
        },
        persist: None,
    }
}

#[test]
fn raise_and_keep_need_the_entry_the_capture_read() {
    let c = Timestamp::new(20);
    let none = BTreeMap::new();
    let current = manifest(&[(KP, entry(10, 7)), (KI, DerivedState::RebuildRequired)]);
    // The entries the capture read: kept as is, raised with the file kept.
    assert_eq!(
        derived_entry(&captured(KP, RepCapture::Keep, 10), c, &current, &none),
        Ok(entry(10, 7))
    );
    assert_eq!(
        derived_entry(&captured(KP, RepCapture::Raise, 10), c, &current, &none),
        Ok(entry(20, 7))
    );
    // Mismatches: another `replay_from`, a kind 4 entry, no entry at all.
    for (key, read) in [(KP, 9), (KP, 11), (KI, 10)] {
        for decision in [RepCapture::Keep, RepCapture::Raise] {
            let what = format!("{key:?} {decision:?} read at {read}");
            let r = captured(key, decision, read);
            assert!(derived_entry(&r, c, &current, &none).is_err(), "{what}");
        }
    }
    let empty = manifest(&[]);
    assert!(derived_entry(&captured(KP, RepCapture::Keep, 10), c, &empty, &none).is_err());
    // A write without its file is the same kind of bug; with it, kind 5 at `c`.
    let w = || captured(KI, RepCapture::Write(dummy_root()), 0);
    assert!(derived_entry(&w(), c, &current, &none).is_err());
    let written = BTreeMap::from([(KI, file(9))]);
    assert_eq!(derived_entry(&w(), c, &current, &written), Ok(entry(20, 9)));
    assert_eq!(
        derived_entry(
            &captured(KP, RepCapture::RebuildRequired, 10),
            c,
            &current,
            &none
        ),
        Ok(DerivedState::RebuildRequired)
    );
}

/// An index root for `Write` captures (its content is not read here).
fn dummy_root() -> rizzdb_index::persist::RepRoot {
    rizzdb_index::persist::RepRoot::Index(std::sync::Arc::new(crate::index::IndexRoot::empty(
        1,
        Timestamp::ZERO,
    )))
}

#[test]
fn a_kind_5_entry_names_a_file_of_its_kind_from_the_manifest_or_this_attempt() {
    let current = manifest(&[(KP, entry(10, 7)), (KI, entry(10, 8))]);
    let created = BTreeSet::from([FileId(12)]);
    let check = |key, state| check_derived_file("MANIFEST-4", key, state, &current, &created);
    // Carried from the current manifest with its kind, or created by this attempt.
    assert!(check(KP, entry(20, 7)).is_ok());
    assert!(check(KI, entry(10, 8)).is_ok());
    assert!(check(KI, entry(20, 12)).is_ok());
    assert!(check(KP, DerivedState::RebuildRequired).is_ok());
    // A stale file of the same kind, e.g. written by a previous attempt that failed (its id
    // was allocated, its file retired, but never installed): neither referenced nor
    // created by this attempt.
    let e = check(KP, entry(20, 11)).unwrap_err().to_string();
    assert!(e.contains("file 11 neither in the current manifest"), "{e}");
    // A referenced file with another length or CRC.
    let mut other = file(7);
    other.len += 1;
    let state = DerivedState::Persisted(DerivedEntry {
        replay_from: Timestamp::new(20),
        file: other,
    });
    assert!(check(KP, state).is_err());
}
