//! Format 8's edit log: the golden encoding of each op, the apply
//! goldens on fixed base entries (payload version 1's rules, ADR-0036 decision 1), and each rule
//! of recovery's read (ADR-0036 decision 4), each with its own test.

use std::collections::BTreeMap;

use rizzdb_core::{Error, IndexId, TableId, Timestamp};

use super::*;
use crate::manifest::{
    DerivedEntry, EditDecodeErrorKind, FullStateEntry, IndexTreeEntry, LsmEntry, LsmTree,
    ManifestDecode, ManifestV2, RunRef, TableComponent, manifest_name, newest_valid_manifest,
};
use crate::sim::SimVfs;
use crate::vfs::Vfs;

const SALT: u64 = 0x1122_3344_5566_7788;

fn ts(t: u64) -> Timestamp {
    Timestamp::new(t)
}

fn fref(id: u64) -> FileRef {
    FileRef {
        id: FileId(id),
        len: 100 + id,
        footer_crc: 7 * id as u32,
    }
}

fn run(id: u64, min_ts: u64, max_ts: u64, min_key: &str, max_key: &str) -> RunRef {
    RunRef {
        file: fref(id),
        entries: 10 * id,
        data_bytes: 1_000 * id,
        min_ts: ts(min_ts),
        max_ts: ts(max_ts),
        min_key: min_key.as_bytes().into(),
        max_key: max_key.as_bytes().into(),
    }
}

const T_FULL: TableId = TableId::new(2);
const T_LSM: TableId = TableId::new(4);
const I9: IndexId = IndexId::new(9);
const I11: IndexId = IndexId::new(11);
const D1: RepKey = RepKey::Index(IndexId::new(1));
const D3: RepKey = RepKey::Index(IndexId::new(3));

fn full_base() -> TableComponent {
    TableComponent::FullState(FullStateEntry {
        table: T_FULL,
        replay_from: ts(10),
        next_sequence: 5,
        file: Some(fref(2)),
    })
}

/// The fixed LSM base entry of the apply goldens: `replay_from` 20, rows level 0 `[3, 4]`
/// (newest first), level 1 `[5, 6]`; index 9 `Building` with no runs.
fn lsm_base() -> LsmEntry {
    LsmEntry {
        table: T_LSM,
        replay_from: ts(20),
        next_sequence: 30,
        live_bytes: 500,
        rows: LsmTree {
            levels: vec![
                vec![run(3, 15, 20, "k", "p"), run(4, 11, 14, "a", "z")],
                vec![run(5, 1, 10, "a", "c"), run(6, 1, 10, "d", "f")],
            ],
        },
        indexes: vec![IndexTreeEntry {
            index: I9,
            state: IndexTreeState::Building,
            tree: LsmTree::default(),
        }],
    }
}

/// The fixed base manifest: `MANIFEST-5`, `checkpoint_ts` 10, `next_file_id` 100, the system
/// file 1, the full-state table 2, the LSM table 4, derived 1 `rebuild-required` and 3
/// persisted at 8 (file 8).
fn base() -> ManifestV2 {
    ManifestV2 {
        n: 5,
        checkpoint_ts: ts(10),
        next_file_id: FileId(100),
        system: SystemEntry {
            replay_from: ts(10),
            file: Some(fref(1)),
        },
        tables: BTreeMap::from([
            (T_FULL, full_base()),
            (T_LSM, TableComponent::Lsm(lsm_base())),
        ]),
        derived: BTreeMap::from([
            (D1, DerivedState::RebuildRequired),
            (
                D3,
                DerivedState::Persisted(DerivedEntry {
                    replay_from: ts(8),
                    file: fref(8),
                }),
            ),
        ]),
        index_segments: BTreeMap::new(),
        blobs: BTreeMap::new(),
    }
}

fn one(op: EditOp) -> ManifestEdit {
    ManifestEdit::new(vec![op])
}

fn table(t: TableId, edit: ComponentEdit) -> EditOp {
    EditOp::Table { table: t, edit }
}

/// `base()` with `edit` applied, checked by the manifest-wide rules too.
#[track_caller]
fn applied(edit: &ManifestEdit) -> ManifestV2 {
    let mut m = base();
    edit.apply_to(&mut m).expect("applies");
    m.check().expect("the result satisfies every rule");
    m
}

#[track_caller]
fn refused(edit: &ManifestEdit, reason: &str) {
    let mut m = base();
    let err = edit
        .apply_to(&mut m)
        .expect_err("must not apply")
        .to_string();
    assert!(err.contains(reason), "{err:?}, expected {reason:?}");
}

/// `base()` with its LSM entry replaced by `e`.
fn with_lsm(e: LsmEntry) -> ManifestV2 {
    let mut m = base();
    m.tables.insert(T_LSM, TableComponent::Lsm(e));
    m
}

// ---- golden encodings ------------------------------------------------------------------------

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// One instance of every op and `ComponentEdit` sub-op, with the payload version 1 encoding of
/// the edit holding it alone.
fn golden_ops() -> Vec<(EditOp, &'static str)> {
    let small_lsm = LsmEntry::empty(TableId::new(6), ts(3), 4, 5);
    vec![
        (
            EditOp::Checkpoint {
                checkpoint_ts: ts(25),
                system: fref(20),
            },
            "0101000000011900000000000000140000000000000078000000000000008c000000",
        ),
        (
            table(
                T_FULL,
                ComponentEdit::Replace(TableComponent::FullState(FullStateEntry {
                    table: T_FULL,
                    replay_from: ts(25),
                    next_sequence: 9,
                    file: Some(fref(21)),
                })),
            ),
            "010100000002020000000102012800000002000000190000000000000009000000000000001500000000000000790000000000000093000000",
        ),
        (
            table(
                TableId::new(6),
                ComponentEdit::Replace(TableComponent::Lsm(small_lsm)),
            ),
            "01010000000206000000010301230000000600000003000000000000000400000000000000050000000000000001000000000000",
        ),
        (
            table(
                T_LSM,
                ComponentEdit::RaiseReplayFrom {
                    ts: ts(25),
                    next_sequence: 28,
                },
            ),
            "010100000002040000000219000000000000001c00000000000000",
        ),
        (
            table(
                T_LSM,
                ComponentEdit::AddL0Runs {
                    runs: vec![
                        (LsmTreeKind::Rows, run(10, 21, 23, "b", "c")),
                        (LsmTreeKind::Index(I9), run(12, 21, 26, "a", "a")),
                    ],
                    indexes: vec![(I9, IndexTreeState::Backfilled)],
                    ts: ts(26),
                    next_sequence: 40,
                    live_bytes: 900,
                },
            ),
            "010100000002040000000302000000010a000000000000006e000000000000004600000064000000000000001027000000000000150000000000000017000000000000000100000062010000006303090000000c000000000000007000000000000000540000007800000000000000e02e00000000000015000000000000001a0000000000000001000000610100000061010009000000021a0000000000000028000000000000008403000000000000",
        ),
        (
            table(
                T_LSM,
                ComponentEdit::InstallBackfill {
                    index: I9,
                    runs: vec![run(15, 1, 9, "a", "c")],
                },
            ),
            "010100000002040000000409000000010000000f000000000000007300000000000000690000009600000000000000983a0000000000000100000000000000090000000000000001000000610100000063",
        ),
        (
            table(
                T_LSM,
                ComponentEdit::ApplyLevelEdit {
                    tree: LsmTreeKind::Index(I9),
                    removed: vec![(0, FileId(7)), (1, FileId(5))],
                    level: 1,
                    added: vec![run(17, 1, 18, "a", "b")],
                },
            ),
            "010100000002040000000503090000000200000000070000000000000001050000000000000001010000001100000000000000750000000000000077000000aa0000000000000068420000000000000100000000000000120000000000000001000000610100000062",
        ),
        (
            EditOp::RemoveTable { table: T_FULL },
            "01010000000302000000",
        ),
        (
            EditOp::Derived {
                key: D1,
                state: Some(DerivedState::RebuildRequired),
            },
            "01010000000401040106000000020100000001",
        ),
        (
            EditOp::Derived {
                key: D3,
                state: Some(DerivedState::Persisted(DerivedEntry {
                    replay_from: ts(9),
                    file: fref(30),
                })),
            },
            "01010000000401050121000000020300000009000000000000001e000000000000008200000000000000d2000000",
        ),
        (
            EditOp::Derived {
                key: D3,
                state: None,
            },
            "010100000004000203000000",
        ),
        (
            EditOp::NextFileId { next: FileId(200) },
            "010100000005c800000000000000",
        ),
    ]
}

/// The golden encoding of each op (exit 2): any change is a new payload version.
#[test]
fn edit_op_goldens() {
    let mut drift = Vec::new();
    for (op, golden) in golden_ops() {
        let edit = one(op.clone());
        let bytes = edit.encode();
        if hex(&bytes) != golden {
            drift.push(format!("{op:?}\n    {}", hex(&bytes)));
        }
        assert_eq!(
            ManifestEdit::decode(&bytes),
            Ok(edit),
            "round trip of {op:?}"
        );
    }
    assert!(drift.is_empty(), "encodings differ:\n{}", drift.join("\n"));
}

/// An edit frame: `salt | seq | len | crc32c | payload`, the CRC over all but itself.
#[test]
fn edit_frame_golden() {
    let edit = one(EditOp::NextFileId { next: FileId(200) });
    let frame = edit_frame(SALT, 3, &edit).unwrap();
    let payload = edit.encode();
    assert_eq!(frame.len(), EDIT_HEADER_LEN + payload.len());
    // salt 0x1122334455667788, seq 3, len 14.
    assert_eq!(
        hex(&frame[..20]),
        "887766554433221103000000000000000e000000"
    );
    let crc = crate::crc32c_append(crate::crc32c(&frame[..20]), &payload);
    assert_eq!(frame[20..24], crc.to_le_bytes());
    assert_eq!(&frame[24..], payload.as_slice());
    assert_eq!(
        hex(&frame),
        "887766554433221103000000000000000e00000075c7e623010100000005c800000000000000"
    );
}

/// Malformed payloads are invalid; a newer binary's are unsupported (exit 2,
/// `unknown_op_is_unsupported` at the codec).
#[test]
fn edit_decode_classifies_failures() {
    let edit = one(EditOp::NextFileId { next: FileId(200) });
    let bytes = edit.encode();
    for cut in 0..bytes.len() {
        assert!(
            matches!(
                ManifestEdit::decode(&bytes[..cut]),
                Err(EditDecodeError {
                    kind: EditDecodeErrorKind::Invalid(_),
                    ..
                })
            ),
            "cut {cut}"
        );
    }
    let mut longer = bytes.clone();
    longer.push(0);
    assert!(matches!(
        ManifestEdit::decode(&longer),
        Err(err @ EditDecodeError {
            kind: EditDecodeErrorKind::Invalid(_),
            ..
        }) if err.to_string().contains("payload not consumed exactly")
    ));
    let unsupported = |bytes: &[u8], reason: &str| match ManifestEdit::decode(bytes) {
        Err(
            err @ EditDecodeError {
                kind: EditDecodeErrorKind::Unsupported(_),
                ..
            },
        ) => assert_eq!(err.to_string(), reason),
        other => panic!("expected Unsupported({reason:?}), got {other:?}"),
    };
    let mut v = bytes.clone();
    v[0] = 2;
    unsupported(&v, "unknown payload version 2");
    v[0] = 0;
    unsupported(&v, "unknown payload version 0");
    let mut v = bytes.clone();
    v[5] = 9;
    unsupported(&v, "op 0: unknown op tag 9");
    // A `Table` op with an unknown `ComponentEdit` sub-tag.
    let mut v = one(table(
        T_LSM,
        ComponentEdit::RaiseReplayFrom {
            ts: ts(1),
            next_sequence: 1,
        },
    ))
    .encode();
    assert_eq!(v[10], 2);
    v[10] = 6;
    unsupported(&v, "op 0: unknown table op 6");
    // A `Derived` op with an unknown sub-tag, rep or state, and a `Replace` entry of an unknown
    // kind or `kind_version`.
    let derived = one(EditOp::Derived {
        key: D1,
        state: Some(DerivedState::RebuildRequired),
    })
    .encode();
    let mut v = derived.clone();
    v[6] = 2;
    unsupported(&v, "op 0: unknown derived op 2");
    let mut v = derived.clone();
    v[13] = 3;
    unsupported(&v, "op 0: derived entry: unknown rep 3");
    let mut v = derived.clone();
    v[18] = 2;
    unsupported(&v, "op 0: derived entry: unknown state 2");
    let mut v = one(EditOp::Derived {
        key: D3,
        state: None,
    })
    .encode();
    v[7] = 4;
    unsupported(&v, "op 0: derived entry: unknown rep 4");
    let replace = one(table(T_FULL, ComponentEdit::Replace(full_base()))).encode();
    let mut v = replace.clone();
    assert_eq!((v[11], v[12]), (2, 1));
    v[11] = 8;
    unsupported(&v, "op 0: unknown kind 8");
    let mut v = replace.clone();
    v[12] = 2;
    unsupported(&v, "op 0: unknown kind_version 2 of kind 2");
    // Known but wrong: a system entry as a `Replace`, rep 1 (a retired projection), an unknown
    // tree tag or index state.
    let invalid = |bytes: &[u8], reason: &str| match ManifestEdit::decode(bytes) {
        Err(
            err @ EditDecodeError {
                kind: EditDecodeErrorKind::Invalid(_),
                ..
            },
        ) => {
            let msg = err.to_string();
            assert!(msg.contains(reason), "{msg:?}, {reason:?}");
        }
        other => panic!("expected Invalid({reason:?}), got {other:?}"),
    };
    let mut v = replace.clone();
    v[11] = 1;
    invalid(&v, "op 0: entry of kind 1, expected [2, 3]");
    let mut v = derived.clone();
    v[13] = 1;
    invalid(
        &v,
        "op 0: derived entry: rep 1 (removed column projection, ADR-0035)",
    );
    let mut v = one(table(
        T_LSM,
        ComponentEdit::ApplyLevelEdit {
            tree: LsmTreeKind::Rows,
            removed: Vec::new(),
            level: 0,
            added: Vec::new(),
        },
    ))
    .encode();
    v[11] = 4;
    invalid(&v, "op 0: unknown tree tag 4");
    let mut v = one(table(
        T_LSM,
        ComponentEdit::AddL0Runs {
            runs: Vec::new(),
            indexes: vec![(I9, IndexTreeState::Building)],
            ts: ts(1),
            next_sequence: 0,
            live_bytes: 0,
        },
    ))
    .encode();
    assert_eq!(v[21], 1);
    v[21] = 3;
    invalid(&v, "op 0: index 9: state 3");
}

/// A multi-op edit round-trips, with its ops in order.
#[test]
fn edits_round_trip() {
    let edit = ManifestEdit::new(golden_ops().into_iter().map(|(op, _)| op).collect());
    assert_eq!(ManifestEdit::decode(&edit.encode()), Ok(edit));
    let empty = ManifestEdit::default();
    assert_eq!(hex(&empty.encode()), "0100000000");
    assert_eq!(ManifestEdit::decode(&empty.encode()), Ok(empty));
}

// ---- apply goldens (payload version 1's rules on fixed base entries) -------------------------

/// `edit_apply_goldens` (exit 2), one test per op: the result of applying it to `base()`.
#[test]
fn edit_apply_goldens_checkpoint() {
    let m = applied(&one(EditOp::Checkpoint {
        checkpoint_ts: ts(25),
        system: fref(20),
    }));
    let mut expected = base();
    expected.checkpoint_ts = ts(25);
    expected.system = SystemEntry {
        replay_from: ts(25),
        file: Some(fref(20)),
    };
    assert_eq!(m, expected);
    // The same timestamp is allowed; going back is not.
    applied(&one(EditOp::Checkpoint {
        checkpoint_ts: ts(10),
        system: fref(20),
    }));
    refused(
        &one(EditOp::Checkpoint {
            checkpoint_ts: ts(9),
            system: fref(20),
        }),
        "op 0: checkpoint_ts 9 below the current 10",
    );
}

#[test]
fn edit_apply_goldens_replace() {
    let next = TableComponent::FullState(FullStateEntry {
        table: T_FULL,
        replay_from: ts(25),
        next_sequence: 9,
        file: Some(fref(21)),
    });
    let m = applied(&one(table(T_FULL, ComponentEdit::Replace(next.clone()))));
    let mut expected = base();
    expected.tables.insert(T_FULL, next.clone());
    assert_eq!(m, expected);
    // A new table's first entry, full-state or LSM.
    let created = TableComponent::Lsm(LsmEntry::empty(TableId::new(6), ts(3), 4, 5));
    let m = applied(&one(table(
        TableId::new(6),
        ComponentEdit::Replace(created.clone()),
    )));
    let mut expected = base();
    expected.tables.insert(TableId::new(6), created.clone());
    assert_eq!(m, expected);
    refused(
        &one(table(T_LSM, ComponentEdit::Replace(created.clone()))),
        "Replace of table 4 names table 6",
    );
    refused(
        &one(table(TableId::new(6), ComponentEdit::Replace(next))),
        "Replace of table 6 names table 2",
    );
    let lsm_over = TableComponent::Lsm(LsmEntry::empty(T_FULL, ts(3), 4, 5));
    refused(
        &one(table(T_FULL, ComponentEdit::Replace(lsm_over))),
        "Replace of table 2 with an LSM entry over an existing entry",
    );
    let full_over = TableComponent::FullState(FullStateEntry {
        table: T_LSM,
        replay_from: ts(25),
        next_sequence: 9,
        file: Some(fref(21)),
    });
    refused(
        &one(table(T_LSM, ComponentEdit::Replace(full_over))),
        "Replace of LSM table 4",
    );
}

/// `RaiseReplayFrom` takes the maximum of `replay_from` and of `next_sequence`, each on its own.
#[test]
fn edit_apply_goldens_raise_replay_from() {
    let raise = |t, at, seq| {
        one(table(
            t,
            ComponentEdit::RaiseReplayFrom {
                ts: ts(at),
                next_sequence: seq,
            },
        ))
    };
    // Both up.
    let mut e = lsm_base();
    e.replay_from = ts(25);
    e.next_sequence = 31;
    assert_eq!(applied(&raise(T_LSM, 25, 31)), with_lsm(e));
    // `replay_from` up, `next_sequence` kept (28 < 30).
    let mut e = lsm_base();
    e.replay_from = ts(25);
    assert_eq!(applied(&raise(T_LSM, 25, 28)), with_lsm(e));
    // `replay_from` kept (15 < 20), `next_sequence` up.
    let mut e = lsm_base();
    e.next_sequence = 40;
    assert_eq!(applied(&raise(T_LSM, 15, 40)), with_lsm(e));
    // Both kept.
    assert_eq!(applied(&raise(T_LSM, 15, 3)), base());
    // A full-state entry, the same rule.
    let mut expected = base();
    expected.tables.insert(
        T_FULL,
        TableComponent::FullState(FullStateEntry {
            table: T_FULL,
            replay_from: ts(12),
            next_sequence: 5,
            file: Some(fref(2)),
        }),
    );
    assert_eq!(applied(&raise(T_FULL, 12, 3)), expected);
    refused(
        &raise(TableId::new(6), 12, 3),
        "RaiseReplayFrom of table 6 without an entry",
    );
}

/// `AddL0Runs`: at or above `replay_from` the runs go to the front of level 0 oldest first,
/// named runs are skipped, and `replay_from`, `next_sequence`, `live_bytes` and the index
/// states move; below it every run must be skipped and nothing moves.
#[test]
fn edit_apply_goldens_add_l0_runs() {
    let add = |runs: Vec<(LsmTreeKind, RunRef)>, at: u64, indexes| {
        one(table(
            T_LSM,
            ComponentEdit::AddL0Runs {
                runs,
                indexes,
                ts: ts(at),
                next_sequence: 40,
                live_bytes: 900,
            },
        ))
    };
    let (r10, r11, r12) = (
        run(10, 21, 23, "b", "c"),
        run(11, 24, 26, "x", "y"),
        run(12, 21, 26, "a", "a"),
    );
    // Oldest first per tree: 10 then 11 into rows, 12 into index 9; index 9 becomes
    // `Backfilled`, index 11 is added empty.
    let m = applied(&add(
        vec![
            (LsmTreeKind::Rows, r10.clone()),
            (LsmTreeKind::Rows, r11.clone()),
            (LsmTreeKind::Index(I9), r12.clone()),
        ],
        26,
        vec![
            (I9, IndexTreeState::Backfilled),
            (I11, IndexTreeState::Building),
        ],
    ));
    let mut e = lsm_base();
    e.replay_from = ts(26);
    e.next_sequence = 40;
    e.live_bytes = 900;
    e.rows.levels[0] = vec![
        r11.clone(),
        r10.clone(),
        run(3, 15, 20, "k", "p"),
        run(4, 11, 14, "a", "z"),
    ];
    e.indexes = vec![
        IndexTreeEntry {
            index: I9,
            state: IndexTreeState::Backfilled,
            tree: LsmTree {
                levels: vec![vec![r12.clone()]],
            },
        },
        IndexTreeEntry {
            index: I11,
            state: IndexTreeState::Building,
            tree: LsmTree::default(),
        },
    ];
    assert_eq!(m, with_lsm(e));
    // A named run (3) is skipped; an unlisted index (9) is removed; `next_sequence` takes the
    // maximum.
    let m = applied(&one(table(
        T_LSM,
        ComponentEdit::AddL0Runs {
            runs: vec![
                (LsmTreeKind::Rows, run(3, 15, 20, "k", "p")),
                (LsmTreeKind::Rows, r10.clone()),
            ],
            indexes: Vec::new(),
            ts: ts(23),
            next_sequence: 12,
            live_bytes: 700,
        },
    )));
    let mut e = lsm_base();
    e.replay_from = ts(23);
    e.live_bytes = 700;
    e.rows.levels[0].insert(0, r10.clone());
    e.indexes.clear();
    assert_eq!(m, with_lsm(e));
    // At `replay_from` exactly with every run named: the counters move, the runs do not.
    let m = applied(&add(
        vec![(LsmTreeKind::Rows, run(3, 15, 20, "k", "p"))],
        20,
        Vec::new(),
    ));
    let mut e = lsm_base();
    e.next_sequence = 40;
    e.live_bytes = 900;
    e.indexes.clear();
    assert_eq!(m, with_lsm(e));
    // Below `replay_from` (20): a named run and a run a compaction already covered
    // (`max_ts ≤ replay_from`, not named) are skipped, and nothing else moves, the index
    // states included.
    let below = add(
        vec![
            (LsmTreeKind::Rows, run(3, 15, 20, "k", "p")),
            (LsmTreeKind::Rows, run(14, 16, 17, "c", "d")),
        ],
        18,
        vec![(I11, IndexTreeState::Building)],
    );
    assert_eq!(applied(&below), base());
    // Below `replay_from`, a run that is not covered is an error.
    refused(
        &add(
            vec![(LsmTreeKind::Rows, run(13, 19, 22, "c", "d"))],
            18,
            Vec::new(),
        ),
        "AddL0Runs of table 4 at 18 below its replay_from 20",
    );
    refused(
        &add(
            vec![(LsmTreeKind::Rows, run(13, 21, 27, "c", "d"))],
            26,
            Vec::new(),
        ),
        "run 13 max_ts 27 above 26",
    );
    refused(
        &add(
            vec![(LsmTreeKind::Rows, run(13, 20, 22, "c", "d"))],
            26,
            Vec::new(),
        ),
        "run 13 min_ts 20 not above replay_from 20",
    );
    refused(
        &add(vec![(LsmTreeKind::Index(I11), r10)], 26, Vec::new()),
        "AddL0Runs of table 4: no Index(IndexId(11)) tree",
    );
    let to_full = one(table(
        T_FULL,
        ComponentEdit::AddL0Runs {
            runs: Vec::new(),
            indexes: Vec::new(),
            ts: ts(26),
            next_sequence: 0,
            live_bytes: 0,
        },
    ));
    refused(&to_full, "AddL0Runs to full-state table 2");
}

#[test]
fn edit_apply_goldens_install_backfill() {
    let runs = vec![run(15, 1, 9, "a", "c"), run(16, 2, 19, "d", "e")];
    let m = applied(&one(table(
        T_LSM,
        ComponentEdit::InstallBackfill {
            index: I9,
            runs: runs.clone(),
        },
    )));
    let mut e = lsm_base();
    e.indexes[0].state = IndexTreeState::Backfilled;
    e.indexes[0].tree.levels = vec![Vec::new(); 6];
    e.indexes[0].tree.levels.push(runs.clone());
    assert_eq!(m, with_lsm(e));
    refused(
        &one(table(
            T_LSM,
            ComponentEdit::InstallBackfill {
                index: I11,
                runs: runs.clone(),
            },
        )),
        "backfill install of table 4: no index 11 tree",
    );
    // Twice: the last level is not empty.
    let mut m = base();
    let install = one(table(
        T_LSM,
        ComponentEdit::InstallBackfill { index: I9, runs },
    ));
    install.apply_to(&mut m).unwrap();
    assert!(
        install
            .apply_to(&mut m)
            .unwrap_err()
            .to_string()
            .contains("the last level is not empty")
    );
}

#[test]
fn edit_apply_goldens_apply_level_edit() {
    let level_edit = |tree, removed: Vec<(usize, u64)>, level, added| {
        one(table(
            T_LSM,
            ComponentEdit::ApplyLevelEdit {
                tree,
                removed: removed.into_iter().map(|(l, id)| (l, FileId(id))).collect(),
                level,
                added,
            },
        ))
    };
    // A merge of level 0's 4 and level 1's 5 into level 1, sorted by key there.
    let r17 = run(17, 1, 14, "a", "b");
    let m = applied(&level_edit(
        LsmTreeKind::Rows,
        vec![(0, 4), (1, 5)],
        1,
        vec![r17.clone()],
    ));
    let mut e = lsm_base();
    e.rows.levels = vec![
        vec![run(3, 15, 20, "k", "p")],
        vec![r17, run(6, 1, 10, "d", "f")],
    ];
    assert_eq!(m, with_lsm(e));
    // Level 0 output goes where the first removed level-0 run was.
    let r18 = run(18, 15, 20, "k", "p");
    let m = applied(&level_edit(
        LsmTreeKind::Rows,
        vec![(0, 3)],
        0,
        vec![r18.clone()],
    ));
    let mut e = lsm_base();
    e.rows.levels[0][0] = r18;
    assert_eq!(m, with_lsm(e));
    // A trivial move of run 4 to level 2: the tree grows to three levels; emptied
    // trailing levels are dropped.
    let m = applied(&level_edit(
        LsmTreeKind::Rows,
        vec![(0, 4)],
        2,
        vec![run(4, 11, 14, "a", "z")],
    ));
    let mut e = lsm_base();
    e.rows.levels[0] = vec![run(3, 15, 20, "k", "p")];
    e.rows.levels.push(vec![run(4, 11, 14, "a", "z")]);
    assert_eq!(m, with_lsm(e));
    let m = applied(&level_edit(
        LsmTreeKind::Rows,
        vec![(1, 5), (1, 6)],
        1,
        Vec::new(),
    ));
    let mut e = lsm_base();
    e.rows.levels.truncate(1);
    assert_eq!(m, with_lsm(e));
    // Stale removals are errors.
    refused(
        &level_edit(LsmTreeKind::Rows, vec![(0, 99)], 1, Vec::new()),
        "stale edit: run 99 is not in level 0",
    );
    refused(
        &level_edit(LsmTreeKind::Rows, vec![(1, 3)], 1, Vec::new()),
        "stale edit: run 3 is not in level 1",
    );
    refused(
        &level_edit(LsmTreeKind::Rows, Vec::new(), 7, Vec::new()),
        "output level 7 beyond 6",
    );
    refused(
        &level_edit(LsmTreeKind::Index(I11), Vec::new(), 1, Vec::new()),
        "level edit of table 4: no Index(IndexId(11)) tree",
    );
}

#[test]
fn edit_apply_goldens_remove_table() {
    let m = applied(&one(EditOp::RemoveTable { table: T_FULL }));
    let mut expected = base();
    expected.tables.remove(&T_FULL);
    assert_eq!(m, expected);
    refused(
        &one(EditOp::RemoveTable {
            table: TableId::new(6),
        }),
        "RemoveTable of table 6 without an entry",
    );
}

#[test]
fn edit_apply_goldens_derived() {
    let persisted = DerivedState::Persisted(DerivedEntry {
        replay_from: ts(9),
        file: fref(30),
    });
    // Set over an existing entry, set a new one, remove one.
    let m = applied(&one(EditOp::Derived {
        key: D1,
        state: Some(persisted),
    }));
    let mut expected = base();
    expected.derived.insert(D1, persisted);
    assert_eq!(m, expected);
    let d5 = RepKey::Index(IndexId::new(5));
    let m = applied(&one(EditOp::Derived {
        key: d5,
        state: Some(DerivedState::RebuildRequired),
    }));
    let mut expected = base();
    expected.derived.insert(d5, DerivedState::RebuildRequired);
    assert_eq!(m, expected);
    let m = applied(&one(EditOp::Derived {
        key: D3,
        state: None,
    }));
    let mut expected = base();
    expected.derived.remove(&D3);
    assert_eq!(m, expected);
    refused(
        &one(EditOp::Derived {
            key: d5,
            state: None,
        }),
        "removal of derived entry Index(IndexId(5)) without one",
    );
}

#[test]
fn edit_apply_goldens_next_file_id() {
    let m = applied(&one(EditOp::NextFileId { next: FileId(200) }));
    let mut expected = base();
    expected.next_file_id = FileId(200);
    assert_eq!(m, expected);
    assert_eq!(
        applied(&one(EditOp::NextFileId { next: FileId(100) })),
        base()
    );
    refused(
        &one(EditOp::NextFileId { next: FileId(99) }),
        "op 0: next_file_id 99 below the current 100",
    );
}

/// The ops of one edit apply in order, each seeing the earlier ones; the manifest-wide rules
/// are checked on the result, not by `apply_to`.
#[test]
fn edit_apply_goldens_ops_in_order() {
    let r150 = run(150, 21, 23, "b", "c");
    let flush = table(
        T_LSM,
        ComponentEdit::AddL0Runs {
            runs: vec![(LsmTreeKind::Rows, r150.clone())],
            indexes: vec![(I9, IndexTreeState::Building)],
            ts: ts(23),
            next_sequence: 30,
            live_bytes: 500,
        },
    );
    let m = applied(&ManifestEdit::new(vec![
        EditOp::NextFileId { next: FileId(200) },
        flush.clone(),
        EditOp::RemoveTable { table: T_FULL },
    ]));
    let mut e = lsm_base();
    e.replay_from = ts(23);
    e.rows.levels[0].insert(0, r150);
    let mut expected = with_lsm(e);
    expected.next_file_id = FileId(200);
    expected.tables.remove(&T_FULL);
    assert_eq!(m, expected);
    // Without the lease the ops apply, and the result breaks a manifest-wide rule.
    let mut m = base();
    one(flush.clone()).apply_to(&mut m).unwrap();
    assert_eq!(
        m.check().unwrap_err().to_string(),
        "file id 150 not below next_file_id 100"
    );
    // The first op that fails is named.
    refused(
        &ManifestEdit::new(vec![
            flush,
            EditOp::RemoveTable {
                table: TableId::new(6),
            },
        ]),
        "op 1: RemoveTable of table 6 without an entry",
    );
}

// ---- recovery's read (ADR-0036 decision 4) --------------------------------------------------

/// `base()` numbered `n`.
fn base_n(n: u64) -> ManifestV2 {
    let mut m = base();
    m.n = n;
    m
}

/// A format 8 file: `m`'s snapshot under `salt`, then `edits` as frames 1, 2, ...
fn file_of(m: &ManifestV2, salt: u64, edits: &[ManifestEdit]) -> Vec<u8> {
    let mut bytes = m.encode(salt).unwrap();
    for (i, e) in edits.iter().enumerate() {
        bytes.extend(edit_frame(salt, i as u64 + 1, e).unwrap());
    }
    bytes
}

fn put(vfs: &SimVfs, n: u64, bytes: &[u8]) {
    let mut f = vfs.create(&manifest_name(n)).unwrap();
    f.append(bytes).unwrap();
    f.sync().unwrap();
    vfs.sync_dir().unwrap();
}

/// A directory with the valid `MANIFEST-4` and `MANIFEST-5` holding `bytes`.
fn dir_with(bytes: &[u8]) -> SimVfs {
    let vfs = SimVfs::new(1);
    put(&vfs, 4, &base_n(4).encode(SALT ^ 1).unwrap());
    put(&vfs, 5, bytes);
    vfs
}

fn newest(vfs: &SimVfs) -> crate::Result<Option<ManifestV2>> {
    newest_valid_manifest(vfs, &vfs.list().unwrap())
}

#[track_caller]
fn corrupted_with(bytes: &[u8], reason: &str) {
    match newest(&dir_with(bytes)) {
        Err(Error::CheckpointCorrupted(c)) => {
            assert_eq!(c.file, manifest_name(5));
            assert!(
                c.reason.contains(reason),
                "{:?}, expected {reason:?}",
                c.reason
            );
        }
        other => panic!("expected CheckpointCorrupted ({reason}), got {other:?}"),
    }
    assert!(matches!(
        ManifestV2::decode_outcome(&manifest_name(5), bytes),
        ManifestDecode::Corrupted(_)
    ));
}

fn lease(next: u64) -> ManifestEdit {
    one(EditOp::NextFileId { next: FileId(next) })
}

/// The edits of the log apply in order after the snapshot.
#[test]
fn edits_after_the_snapshot_are_applied() {
    let edits = [
        lease(200),
        one(EditOp::RemoveTable { table: T_FULL }),
        one(EditOp::Checkpoint {
            checkpoint_ts: ts(30),
            system: fref(150),
        }),
    ];
    let bytes = file_of(&base_n(5), SALT, &edits);
    let mut expected = base_n(5);
    for e in &edits {
        e.apply_to(&mut expected).unwrap();
    }
    assert_eq!(expected.next_file_id, FileId(200));
    assert_eq!(newest(&dir_with(&bytes)).unwrap(), Some(expected));
}

/// A torn snapshot (short, or CRC-invalid) falls back to the previous manifest, whatever
/// follows it.
#[test]
fn torn_snapshot_falls_back() {
    let bytes = file_of(&base_n(5), SALT, &[lease(200)]);
    let snapshot = base_n(5).encode(SALT).unwrap().len();
    let fallback = Some(base_n(4));
    for cut in 0..snapshot {
        assert_eq!(
            newest(&dir_with(&bytes[..cut])).unwrap(),
            fallback,
            "cut {cut}"
        );
    }
    for at in [0, 8, 9, 20, 41, snapshot - 5, snapshot - 1] {
        let mut flipped = bytes.clone();
        flipped[at] ^= 0x10;
        assert_eq!(newest(&dir_with(&flipped)).unwrap(), fallback, "byte {at}");
    }
    // The snapshot's length comes from its framing: a smaller `entry_count` is a torn one.
    let mut fewer = bytes.clone();
    fewer[40] -= 1;
    assert_eq!(newest(&dir_with(&fewer)).unwrap(), fallback);
}

/// A torn last edit (short, or CRC-invalid) is dropped: the manifest is the snapshot with the
/// edits before it.
#[test]
fn torn_last_edit_is_dropped() {
    let edits = [lease(200), lease(300)];
    let bytes = file_of(&base_n(5), SALT, &edits);
    let one_frame = edit_frame(SALT, 2, &edits[1]).unwrap().len();
    let after_first = {
        let mut m = base_n(5);
        edits[0].apply_to(&mut m).unwrap();
        Some(m)
    };
    for cut in bytes.len() - one_frame..bytes.len() {
        assert_eq!(
            newest(&dir_with(&bytes[..cut])).unwrap(),
            after_first,
            "cut {cut}"
        );
    }
    for at in bytes.len() - one_frame..bytes.len() {
        let mut flipped = bytes.clone();
        flipped[at] ^= 0x01;
        assert_eq!(
            newest(&dir_with(&flipped)).unwrap(),
            after_first,
            "byte {at}"
        );
    }
    // Zeros after the last frame (a preallocated or zero-filled tail) are a tear too.
    let mut zeros = bytes.clone();
    zeros.extend([0; 100]);
    let mut all = base_n(5);
    for e in &edits {
        e.apply_to(&mut all).unwrap();
    }
    assert_eq!(newest(&dir_with(&zeros)).unwrap(), Some(all));
    // A tear in the first frame leaves the snapshot alone.
    let first = edit_frame(SALT, 1, &edits[0]).unwrap().len();
    let snapshot = bytes.len() - first - one_frame;
    assert_eq!(
        newest(&dir_with(&bytes[..snapshot + first - 1])).unwrap(),
        Some(base_n(5))
    );
}

/// A CRC-valid frame after a torn one, with a higher `seq`, is a hole: `CheckpointCorrupted`,
/// never a silent drop or a fallback.
#[test]
fn edit_after_tear_is_corruption() {
    let edits = [lease(200), lease(300), lease(400)];
    let bytes = file_of(&base_n(5), SALT, &edits);
    let third = edit_frame(SALT, 3, &edits[2]).unwrap().len();
    let second_end = bytes.len() - third;
    // The second frame's payload damaged: frame 3 follows a tear.
    let mut damaged = bytes.clone();
    damaged[second_end - 1] ^= 1;
    corrupted_with(&damaged, "(a hole after edit 1)");
    // The second frame half written, frame 3 right after it.
    let second = edit_frame(SALT, 2, &edits[1]).unwrap();
    let mut short = bytes[..second_end - second.len()].to_vec();
    short.extend(&second[..second.len() / 2]);
    short.extend(&bytes[second_end..]);
    corrupted_with(&short, "seq 3");
    // Zeros where frame 2 was.
    let mut zeroed = bytes.clone();
    zeroed[second_end - second.len()..second_end].fill(0);
    corrupted_with(&zeroed, "(a hole after edit 1)");
    // A CRC-valid frame with a `seq` at or below the last applied one is no lost edit.
    let mut stale = bytes[..second_end].to_vec();
    stale.extend([0; 7]);
    stale.extend(edit_frame(SALT, 2, &edits[2]).unwrap());
    let mut two = base_n(5);
    edits[0].apply_to(&mut two).unwrap();
    edits[1].apply_to(&mut two).unwrap();
    assert_eq!(newest(&dir_with(&stale)).unwrap(), Some(two));
    // Another file's frame (another salt) after the tear is not this file's.
    let mut foreign = bytes[..second_end].to_vec();
    foreign.extend([0; 3]);
    foreign.extend(edit_frame(SALT ^ 1, 3, &edits[2]).unwrap());
    assert!(newest(&dir_with(&foreign)).unwrap().is_some());
}

/// A CRC-valid edit frame that does not decode, does not apply or carries the wrong `seq` is
/// `CheckpointCorrupted`, with no fallback to the valid `MANIFEST-4`.
#[test]
fn invalid_edit_is_corruption() {
    let snapshot = base_n(5).encode(SALT).unwrap();
    // A frame of raw payload bytes.
    let raw = |seq: u64, payload: &[u8]| {
        let mut w = crate::codec::Writer::new();
        w.u64(SALT);
        w.u64(seq);
        w.len(payload.len());
        let mut frame = w.into_bytes();
        let crc = crate::crc32c_append(crate::crc32c(&frame), payload);
        frame.extend(crc.to_le_bytes());
        frame.extend(payload);
        frame
    };
    let with = |frames: &[Vec<u8>]| {
        let mut b = snapshot.clone();
        for f in frames {
            b.extend(f);
        }
        b
    };
    // Does not decode: truncated, trailing bytes, a wrong entry kind.
    let payload = lease(200).encode();
    corrupted_with(
        &with(&[raw(1, &payload[..payload.len() - 1])]),
        "edit 1: op 0: ",
    );
    let mut longer = payload.clone();
    longer.push(9);
    corrupted_with(
        &with(&[raw(1, &longer)]),
        "edit 1: payload not consumed exactly",
    );
    // Does not apply: the second edit removes a missing table, lowers the lease, or adds a run
    // below the entry's `replay_from`.
    let ok = edit_frame(SALT, 1, &lease(200)).unwrap();
    let gone = edit_frame(
        SALT,
        2,
        &one(EditOp::RemoveTable {
            table: TableId::new(6),
        }),
    )
    .unwrap();
    corrupted_with(
        &with(&[ok.clone(), gone]),
        "edit 2 does not apply: op 0: RemoveTable of table 6 without an entry",
    );
    corrupted_with(
        &with(&[ok.clone(), edit_frame(SALT, 2, &lease(150)).unwrap()]),
        "edit 2 does not apply: op 0: next_file_id 150 below the current 200",
    );
    let stale_flush = one(table(
        T_LSM,
        ComponentEdit::AddL0Runs {
            runs: vec![(LsmTreeKind::Rows, run(150, 19, 22, "c", "d"))],
            indexes: Vec::new(),
            ts: ts(18),
            next_sequence: 0,
            live_bytes: 0,
        },
    ));
    corrupted_with(
        &with(&[ok.clone(), edit_frame(SALT, 2, &stale_flush).unwrap()]),
        "below its replay_from 20",
    );
    // A wrong `seq`: repeated, skipped, or not starting at 1.
    corrupted_with(
        &with(&[ok.clone(), edit_frame(SALT, 1, &lease(300)).unwrap()]),
        "seq 1, expected 2",
    );
    corrupted_with(
        &with(&[ok, edit_frame(SALT, 3, &lease(300)).unwrap()]),
        "seq 3, expected 2",
    );
    corrupted_with(
        &with(&[edit_frame(SALT, 0, &lease(300)).unwrap()]),
        "seq 0, expected 1",
    );
}

/// The manifest after the last edit must satisfy every rule of `decode_checked`, else
/// `CheckpointCorrupted`.
#[test]
fn final_manifest_breaks_a_rule_is_corruption() {
    // A run with an id at the lease's end, no lease raised.
    let flush = one(table(
        T_LSM,
        ComponentEdit::AddL0Runs {
            runs: vec![(LsmTreeKind::Rows, run(100, 21, 22, "c", "d"))],
            indexes: vec![(I9, IndexTreeState::Building)],
            ts: ts(22),
            next_sequence: 30,
            live_bytes: 500,
        },
    ));
    corrupted_with(
        &file_of(&base_n(5), SALT, std::slice::from_ref(&flush)),
        "after 1 edits: file id 100 not below next_file_id 100",
    );
    // The same with the lease raised first is valid.
    let bytes = file_of(&base_n(5), SALT, &[lease(101), flush]);
    assert!(newest(&dir_with(&bytes)).unwrap().is_some());
    // A file referenced twice (the full-state table's file as the system file).
    let twice = one(EditOp::Checkpoint {
        checkpoint_ts: ts(10),
        system: fref(2),
    });
    corrupted_with(
        &file_of(&base_n(5), SALT, &[twice]),
        "after 1 edits: file id 2 referenced twice",
    );
}

/// A CRC-valid snapshot that breaks a structural rule is `CheckpointCorrupted`, not a fallback.
#[test]
fn invalid_snapshot_is_corruption() {
    let mut broken = base_n(5);
    broken.next_file_id = FileId(5);
    corrupted_with(
        &broken.serialize(SALT),
        "snapshot: file id 5 not below next_file_id 5",
    );
    let mut broken = base_n(5);
    broken.system.replay_from = ts(9);
    corrupted_with(
        &broken.serialize(SALT),
        "snapshot: system replay_from 9 differs from checkpoint_ts 10",
    );
    // `n` differs from the name.
    corrupted_with(
        &base_n(6).encode(SALT).unwrap(),
        "snapshot: number 6 differs from the name",
    );
    // With valid edits after it, too.
    let mut broken = base_n(5);
    broken.next_file_id = FileId(5);
    let mut bytes = broken.serialize(SALT);
    bytes.extend(edit_frame(SALT, 1, &lease(200)).unwrap());
    corrupted_with(&bytes, "snapshot: file id 5 not below next_file_id 5");
}

/// An edit frame of a newer binary (an unknown payload version or op) is `Unsupported` naming
/// the file, never a fallback or a tear.
#[test]
fn unknown_op_is_unsupported() {
    let mut cases = Vec::new();
    let mut v2 = lease(200).encode();
    v2[0] = 2;
    cases.push((v2, "edit 2: unknown payload version 2"));
    let mut tag = lease(200).encode();
    tag[5] = 9;
    cases.push((tag, "edit 2: op 0: unknown op tag 9"));
    let mut sub = one(table(
        T_LSM,
        ComponentEdit::RaiseReplayFrom {
            ts: ts(1),
            next_sequence: 1,
        },
    ))
    .encode();
    sub[10] = 7;
    cases.push((sub, "edit 2: op 0: unknown table op 7"));
    for (payload, reason) in cases {
        let mut bytes = file_of(&base_n(5), SALT, &[lease(150)]);
        let mut w = crate::codec::Writer::new();
        w.u64(SALT);
        w.u64(2);
        w.len(payload.len());
        let header = w.into_bytes();
        let crc = crate::crc32c_append(crate::crc32c(&header), &payload);
        bytes.extend(header);
        bytes.extend(crc.to_le_bytes());
        bytes.extend(&payload);
        match newest(&dir_with(&bytes)) {
            Err(Error::Unsupported { message }) => assert!(
                message.contains(&manifest_name(5))
                    && message.contains("written by a newer binary")
                    && message.contains(reason),
                "{message}"
            ),
            other => panic!("expected Unsupported ({reason}), got {other:?}"),
        }
    }
}

#[test]
fn index_segments_edit_apply_undo_and_codec() {
    use crate::files::FileKind;
    use crate::manifest::entries::{
        IndexSegmentFamily, IndexSegmentRef, IndexSegmentsEdit, IndexSegmentsEntry,
    };

    let seg = |id: u64, is_base: bool, min_ts: u64, max_ts: u64, rows: u64| IndexSegmentRef {
        file: fref(id),
        is_base,
        min_ts: ts(min_ts),
        max_ts: ts(max_ts),
        row_count: rows,
    };
    let retired_of = |undo: &EditUndo, m: &ManifestV2| -> Vec<(FileKind, FileId)> {
        let after: std::collections::BTreeSet<FileId> =
            undo.files_after(m).into_iter().map(|(_, f)| f.id).collect();
        undo.files_before()
            .into_iter()
            .filter(|(_, f)| !after.contains(&f.id))
            .map(|(k, f)| (k, f.id))
            .collect()
    };
    let idx = IndexId::new(77);
    let mut m = base();

    // 1. Set creates the entry.
    let edit1 = one(EditOp::IndexSegments {
        index: idx,
        edit: IndexSegmentsEdit::Set(IndexSegmentsEntry {
            index: idx,
            table: T_LSM,
            family: IndexSegmentFamily::Bitmap,
            replay_from: ts(10),
            base: Some(seg(20, true, 0, 10, 500)),
            deltas: Vec::new(),
        }),
    });
    assert_eq!(ManifestEdit::decode(&edit1.encode()).unwrap(), edit1);
    let undo1 = edit1.apply_undoable(&mut m).unwrap();
    assert!(retired_of(&undo1, &m).is_empty());
    assert_eq!(m.index_segments[&idx].base, Some(seg(20, true, 0, 10, 500)));

    // 2. Flush appends a delta segment and raises replay_from.
    let edit2 = one(EditOp::IndexSegments {
        index: idx,
        edit: IndexSegmentsEdit::Flush {
            table: T_LSM,
            family: IndexSegmentFamily::Bitmap,
            segment: seg(21, false, 11, 15, 10),
            replay_from: ts(15),
        },
    });
    assert_eq!(ManifestEdit::decode(&edit2.encode()).unwrap(), edit2);
    let undo2 = edit2.apply_undoable(&mut m).unwrap();
    assert!(retired_of(&undo2, &m).is_empty());
    assert_eq!(
        m.index_segments[&idx].deltas,
        vec![seg(21, false, 11, 15, 10)]
    );
    assert_eq!(m.index_segments[&idx].replay_from, ts(15));

    // 3. Flush a second delta, then delta-only Merge replaces both deltas and retires them.
    let edit3 = one(EditOp::IndexSegments {
        index: idx,
        edit: IndexSegmentsEdit::Flush {
            table: T_LSM,
            family: IndexSegmentFamily::Bitmap,
            segment: seg(22, false, 16, 20, 12),
            replay_from: ts(20),
        },
    });
    let undo3 = edit3.apply_undoable(&mut m).unwrap();
    assert!(retired_of(&undo3, &m).is_empty());
    let edit4 = one(EditOp::IndexSegments {
        index: idx,
        edit: IndexSegmentsEdit::Merge {
            removed: vec![FileId(21), FileId(22)],
            added: seg(23, false, 11, 20, 20),
        },
    });
    assert_eq!(ManifestEdit::decode(&edit4.encode()).unwrap(), edit4);
    let undo4 = edit4.apply_undoable(&mut m).unwrap();
    assert_eq!(
        retired_of(&undo4, &m),
        vec![
            (FileKind::IndexSegment, FileId(21)),
            (FileKind::IndexSegment, FileId(22)),
        ]
    );
    assert_eq!(m.index_segments[&idx].base, Some(seg(20, true, 0, 10, 500)));
    assert_eq!(
        m.index_segments[&idx].deltas,
        vec![seg(23, false, 11, 20, 20)]
    );

    // 4. Base Merge replaces base + delta with a new base and retires both.
    let edit5 = one(EditOp::IndexSegments {
        index: idx,
        edit: IndexSegmentsEdit::Merge {
            removed: vec![FileId(20), FileId(23)],
            added: seg(24, true, 0, 20, 515),
        },
    });
    assert_eq!(ManifestEdit::decode(&edit5.encode()).unwrap(), edit5);
    let undo5 = edit5.apply_undoable(&mut m).unwrap();
    assert_eq!(
        retired_of(&undo5, &m),
        vec![
            (FileKind::IndexSegment, FileId(20)),
            (FileKind::IndexSegment, FileId(23)),
        ]
    );
    assert_eq!(m.index_segments[&idx].base, Some(seg(24, true, 0, 20, 515)));
    assert!(m.index_segments[&idx].deltas.is_empty());

    // 5. RaiseReplayFrom advances replay_from cleanly; failing op rolls back atomically.
    let before = m.clone();
    let bad = ManifestEdit::new(vec![
        EditOp::IndexSegments {
            index: idx,
            edit: IndexSegmentsEdit::RaiseReplayFrom {
                replay_from: ts(25),
            },
        },
        EditOp::IndexSegments {
            index: idx,
            edit: IndexSegmentsEdit::Merge {
                removed: vec![FileId(999)], // missing -> fails
                added: seg(25, true, 0, 25, 515),
            },
        },
    ]);
    assert!(bad.apply_undoable(&mut m).is_err());
    assert_eq!(m, before);

    // 6. Remove drops the entry and retires its remaining base file.
    let edit6 = one(EditOp::IndexSegments {
        index: idx,
        edit: IndexSegmentsEdit::Remove,
    });
    assert_eq!(ManifestEdit::decode(&edit6.encode()).unwrap(), edit6);
    let undo6 = edit6.apply_undoable(&mut m).unwrap();
    assert_eq!(
        retired_of(&undo6, &m),
        vec![(FileKind::IndexSegment, FileId(24))]
    );
    assert!(!m.index_segments.contains_key(&idx));
}
