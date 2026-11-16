//! The install's derived-entry rules on their own (code review of item 5a, L4): mismatches
//! between the capture and the current manifest, and files this attempt did not create
//! (moved out of `lib.rs` in Phase 19; the code is in `checkpoint_capture.rs`).

use std::collections::{BTreeMap, BTreeSet};

use nexdb_core::{IndexId, ProjectionId, Timestamp};
use nexdb_log::files::{FileId, FileRef};
use nexdb_log::manifest::{DerivedEntry, DerivedState, ManifestV2, RepKey, SystemEntry};

use crate::checkpoint_capture::{check_derived_file, derived_entry};
use crate::persist::{CapturedRep, PersistState, RepCapture};

const KP: RepKey = RepKey::Projection(ProjectionId::ZERO);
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
fn dummy_root() -> crate::persist::RepRoot {
    crate::persist::RepRoot::Index(std::sync::Arc::new(crate::index::IndexRoot {
        bitmaps: crate::pmap::PMap::default(),
        dirty: crate::pbitmap::PBitmap::new(),
        dirty_by_ts: crate::pmap::PMap::default(),
        lower: Timestamp::ZERO,
        rows: 0,
    }))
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
    // The current manifest's file of the other kind (the index's file under the
    // projection), and a referenced file with another length or CRC.
    assert!(check(KP, entry(20, 8)).is_err());
    let mut other = file(7);
    other.len += 1;
    let state = DerivedState::Persisted(DerivedEntry {
        replay_from: Timestamp::new(20),
        file: other,
    });
    assert!(check(KP, state).is_err());
}

/// A `RepPersist` that disagrees with the manifest (an engine bug) fails debug builds at
/// the install; release builds install kind 4 instead of failing every later checkpoint,
/// and the next checkpoint writes the representation again (code review of item 5a, L4).
#[test]
#[cfg_attr(
    debug_assertions,
    should_panic(expected = "the capture read an entry at 1")
)]
fn a_persist_mismatch_falls_back_to_rebuild_required_then_writes() {
    use nexdb_core::{ColumnDef, ColumnId, DataType, Row, TableDefInput, Value};
    let e = crate::Engine::create(
        std::sync::Arc::new(nexdb_log::SimVfs::new(1)),
        crate::EngineConfig {
            row_storage: crate::RowStorage::Reference,
            ..crate::EngineConfig::default()
        },
    )
    .unwrap();
    let col = |name: &str| ColumnDef {
        name: name.to_owned(),
        data_type: DataType::Int64,
        nullable: false,
    };
    let (t, _) = e
        .create_table(TableDefInput {
            name: "t".to_owned(),
            columns: vec![col("k"), col("v")],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
    let put = |k: i64| {
        let mut tx = e.begin();
        tx.insert(t, Row::new(vec![Value::Int64(k), Value::Int64(k)]))
            .unwrap();
        tx.commit().unwrap();
    };
    put(0);
    e.create_projection("p", t, vec![ColumnId::ZERO, ColumnId::new(1)])
        .unwrap();
    let wait = std::time::Duration::from_secs(10);
    assert!(e.wait_for_coverage(ProjectionId::ZERO, e.visible_ts(), wait));
    e.checkpoint().unwrap();
    let written = e.current_manifest().derived[&KP];
    assert!(written.persisted().is_some());
    // The bug: `RepPersist` names another entry than the manifest's.
    let persist = e
        .projection_state(ProjectionId::ZERO)
        .unwrap()
        .rep
        .control()
        .persist
        .clone();
    persist.set(PersistState {
        replay_from: Timestamp::new(1),
        ..persist.load()
    });
    put(1); // changed, far below the threshold: `Keep` of the entry at 1
    e.checkpoint().unwrap(); // debug builds panic here
    assert_eq!(
        e.current_manifest().derived[&KP],
        DerivedState::RebuildRequired
    );
    assert_eq!(persist.load(), PersistState::default());
    assert_eq!(e.checkpoint_stats().derived_mismatches, 1, "counted");
    e.checkpoint().unwrap();
    let entry = *e.current_manifest().derived[&KP].persisted().unwrap();
    assert_eq!(entry.replay_from, e.visible_ts(), "written again");
}
