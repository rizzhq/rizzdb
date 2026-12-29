//! Manifest v2 codec tests.

use super::*;
use crate::sim::SimVfs;
use proptest::collection::{btree_map, btree_set, vec};
use proptest::prelude::*;

/// The salt of the snapshot frames these tests encode.
const SALT: u64 = 0x5a17_5a17_0bad_cafe;

// ---- strategies ------------------------------------------------------------------------------

const NO_FILE: FileRef = FileRef {
    id: FileId(0),
    len: 0,
    footer_crc: 0,
};

fn key(large: bool) -> BoxedStrategy<Vec<u8>> {
    if large {
        prop_oneof![
            3 => vec(any::<u8>(), 0..6),
            1 => vec(any::<u8>(), 1_000..1_100),
        ]
        .boxed()
    } else {
        vec(any::<u8>(), 0..6).boxed()
    }
}

/// A run with `min_ts ≤ max_ts ≤ replay_from` and `min_key ≤ max_key`; its file id is assigned
/// later.
fn run(replay_from: u64, large: bool) -> impl Strategy<Value = RunRef> {
    (
        any::<u64>(),
        any::<u64>(),
        0..=replay_from,
        0..=replay_from,
        key(large),
        key(large),
        any::<u64>(),
        any::<u32>(),
    )
        .prop_map(|(entries, data_bytes, a, b, k1, k2, len, crc)| RunRef {
            file: FileRef {
                id: FileId(0),
                len,
                footer_crc: crc,
            },
            entries,
            data_bytes,
            min_ts: Timestamp::new(a.min(b)),
            max_ts: Timestamp::new(a.max(b)),
            min_key: k1.clone().min(k2.clone()).into(),
            max_key: k1.max(k2).into(),
        })
}

/// A level ≥ 1: runs sorted by key, non-overlapping; some runs hold one key (`min == max`).
fn deep_level(
    replay_from: u64,
    large: bool,
    max_runs: usize,
) -> impl Strategy<Value = Vec<RunRef>> {
    (
        btree_set(key(large), 0..2 * max_runs + 1),
        vec(any::<bool>(), 2 * max_runs + 1),
        vec(run(replay_from, large), 2 * max_runs + 1),
    )
        .prop_map(|(keys, singles, runs)| {
            let keys: Vec<_> = keys.into_iter().collect();
            let mut level = Vec::new();
            let mut i = 0;
            while i < keys.len() {
                let mut r = runs[level.len()].clone();
                let width = if singles[level.len()] || i + 1 == keys.len() {
                    1
                } else {
                    2
                };
                r.min_key = keys[i].clone().into();
                r.max_key = keys[i + width - 1].clone().into();
                level.push(r);
                i += width;
            }
            level
        })
}

fn tree(replay_from: u64, large: bool, max_runs: usize) -> impl Strategy<Value = LsmTree> {
    (1..=MAX_LSM_LEVELS).prop_flat_map(move |levels| {
        let l0 = vec(run(replay_from, large), 0..=max_runs).prop_map(|mut v| {
            v.sort_by_key(|r| std::cmp::Reverse(r.max_ts));
            v
        });
        let deeper = vec(deep_level(replay_from, large, max_runs), levels - 1);
        (l0, deeper).prop_map(|(l0, deeper)| LsmTree {
            levels: std::iter::once(l0).chain(deeper).collect(),
        })
    })
}

fn component(large: bool, max_runs: usize) -> impl Strategy<Value = TableComponent> {
    let full = (0u64..1_000, any::<u64>(), any::<u64>(), any::<u32>()).prop_map(
        |(replay_from, next_sequence, len, crc)| {
            TableComponent::FullState(FullStateEntry {
                table: TableId::ZERO,
                replay_from: Timestamp::new(replay_from),
                next_sequence,
                file: Some(FileRef {
                    id: FileId(0),
                    len,
                    footer_crc: crc,
                }),
            })
        },
    );
    let lsm = (0u64..1_000).prop_flat_map(move |replay_from| {
        (
            any::<u64>(),
            any::<u64>(),
            tree(replay_from, large, max_runs),
            // Up to one index tree, in either state.
            proptest::option::of((tree(replay_from, large, max_runs), any::<bool>())),
        )
            .prop_map(move |(next_sequence, live_bytes, rows, index)| {
                TableComponent::Lsm(LsmEntry {
                    indexes: index
                        .into_iter()
                        .map(|(tree, built)| IndexTreeEntry {
                            index: IndexId::new(2),
                            state: if built {
                                IndexTreeState::Backfilled
                            } else {
                                IndexTreeState::Building
                            },
                            tree,
                        })
                        .collect(),
                    table: TableId::ZERO,
                    replay_from: Timestamp::new(replay_from),
                    next_sequence,
                    live_bytes,
                    rows,
                })
            })
    });
    prop_oneof![full, lsm]
}

fn file_refs_mut(m: &mut ManifestV2) -> Vec<&mut FileRef> {
    let mut out: Vec<&mut FileRef> = m.system.file.iter_mut().collect();
    for c in m.tables.values_mut() {
        match c {
            TableComponent::FullState(e) => out.extend(e.file.iter_mut()),
            TableComponent::Lsm(e) => out.extend(
                e.rows
                    .levels
                    .iter_mut()
                    .chain(e.indexes.iter_mut().flat_map(|i| i.tree.levels.iter_mut()))
                    .flatten()
                    .map(|r| &mut r.file),
            ),
        }
    }
    for s in m.derived.values_mut() {
        if let DerivedState::Persisted(e) = s {
            out.push(&mut e.file);
        }
    }
    out
}

/// A derived state: `rebuild-required` (kind 4) or persisted (kind 5) at a raw point that the
/// manifest strategy clamps to `checkpoint_ts`.
fn derived_state() -> impl Strategy<Value = DerivedState> {
    prop_oneof![
        Just(DerivedState::RebuildRequired),
        (0u64..1_000, any::<u64>(), any::<u32>()).prop_map(|(at, len, crc)| {
            DerivedState::Persisted(DerivedEntry {
                replay_from: Timestamp::new(at),
                file: FileRef {
                    id: FileId(0),
                    len,
                    footer_crc: crc,
                },
            })
        }),
    ]
}

/// A valid manifest of every entry kind; file ids are assigned in order from 1 with gaps.
fn manifest(large: bool, max_tables: usize, max_runs: usize) -> impl Strategy<Value = ManifestV2> {
    (
        1u64..1_000_000,
        0u64..1_000,
        any::<u64>(),
        any::<u32>(),
        btree_map(0u32..64, component(large, max_runs), 0..=max_tables),
        btree_map((any::<bool>(), 0u32..64), derived_state(), 0..5),
        vec(0u64..4, 1_000),
        0u64..2_000,
    )
        .prop_map(
            |(n, checkpoint_ts, sys_len, sys_crc, tables, derived, gaps, lease)| {
                let mut m = ManifestV2 {
                    n,
                    checkpoint_ts: Timestamp::new(checkpoint_ts),
                    next_file_id: FileId(0),
                    system: SystemEntry {
                        replay_from: Timestamp::new(checkpoint_ts),
                        file: Some(FileRef {
                            id: FileId(0),
                            len: sys_len,
                            footer_crc: sys_crc,
                        }),
                    },
                    tables: tables
                        .into_iter()
                        .map(|(t, mut c)| {
                            let t = TableId::new(t);
                            match &mut c {
                                TableComponent::FullState(e) => e.table = t,
                                TableComponent::Lsm(e) => e.table = t,
                            }
                            (t, c)
                        })
                        .collect(),
                    derived: derived
                        .into_iter()
                        .map(|((index, id), mut s)| {
                            // Use the second half of the ids for the second group of indexes.
                            let k = RepKey::Index(IndexId::new(if index { id } else { id + 64 }));
                            if let DerivedState::Persisted(e) = &mut s {
                                e.replay_from = e.replay_from.min(Timestamp::new(checkpoint_ts));
                            }
                            (k, s)
                        })
                        .collect(),
                    index_segments: BTreeMap::new(),
                    blobs: BTreeMap::new(),
                };
                let mut next = 1;
                for (i, f) in file_refs_mut(&mut m).into_iter().enumerate() {
                    next += gaps[i % gaps.len()];
                    f.id = FileId(next);
                    next += 1;
                }
                m.next_file_id = FileId(next + lease);
                m
            },
        )
}

fn name(m: &ManifestV2) -> String {
    manifest_name(m.n)
}

fn small_config(cases: u32) -> ProptestConfig {
    ProptestConfig {
        cases,
        ..rizzdb_seed::proptest_config()
    }
}

proptest! {
    #![proptest_config(rizzdb_seed::proptest_config())]

    /// Every kind (system, full-state, LSM trees with 1–7 levels and empty and large keys,
    /// derived kinds 4 and 5 mixed) round-trips; `decode_outcome` dispatches on the magic;
    /// `min_replay_from` and `files()` include persisted derived entries (kind 5) only.
    #[test]
    fn slow_manifest_v2_round_trips(m in manifest(true, 6, 4)) {
        let bytes = m.encode(SALT).map_err(|e| TestCaseError::fail(e.to_string()))?;
        prop_assert_eq!(ManifestV2::decode_checked(&name(&m), &bytes), Ok(m.clone()));
        prop_assert_eq!(ManifestV2::decode(&name(&m), &bytes), Some(m.clone()));
        prop_assert_eq!(ManifestV2::decode(&manifest_name(m.n + 1), &bytes), None);
        let files: Vec<_> = m.files().map(|(_, f)| f).collect();
        prop_assert_eq!(files.len(), file_refs_mut(&mut m.clone()).len());
        let derived_files: Vec<(FileKind, FileRef)> = m
            .derived
            .iter()
            .filter_map(|(k, s)| match s {
                DerivedState::Persisted(e) => Some((k.file_kind(), e.file)),
                DerivedState::RebuildRequired => None,
            })
            .collect();
        let listed: Vec<(FileKind, FileRef)> = m
            .files()
            .filter(|(k, _)| matches!(k, FileKind::Index))
            .collect();
        prop_assert_eq!(listed, derived_files);
        let persisted = m.derived.values().filter_map(|s| match s {
            DerivedState::Persisted(e) => Some(e.replay_from),
            DerivedState::RebuildRequired => None,
        });
        let points: Vec<Timestamp> = m
            .tables
            .values()
            .map(TableComponent::replay_from)
            .chain(persisted)
            .chain([m.checkpoint_ts])
            .collect();
        prop_assert_eq!(Some(m.min_replay_from()), points.iter().copied().min());
        prop_assert_eq!(Some(m.max_replay_from()), points.iter().copied().max());
    }
}

proptest! {
    #![proptest_config(small_config(24))]

    /// Every truncation and every single-bit flip of a manifest is rejected.
    #[test]
    fn slow_manifest_v2_truncations_and_bit_flips_are_rejected(m in manifest(false, 3, 2)) {
        let bytes = m.encode(SALT).map_err(|e| TestCaseError::fail(e.to_string()))?;
        let name = name(&m);
        for cut in 0..bytes.len() {
            prop_assert_eq!(ManifestV2::decode(&name, &bytes[..cut]), None, "cut {}", cut);
        }
        for bit in 0..bytes.len() * 8 {
            let mut flipped = bytes.clone();
            flipped[bit / 8] ^= 1 << (bit % 8);
            prop_assert_eq!(ManifestV2::decode(&name, &flipped), None, "bit {}", bit);
        }
    }
}

proptest! {
    #![proptest_config(small_config(3))]

    /// The same with large keys (about 1 KB): every truncation and bit flip is rejected.
    #[test]
    fn slow_manifest_v2_with_large_keys_rejects_truncations_and_bit_flips(m in manifest(true, 2, 1)) {
        let bytes = m.encode(SALT).map_err(|e| TestCaseError::fail(e.to_string()))?;
        let name = name(&m);
        for cut in 0..bytes.len() {
            prop_assert_eq!(ManifestV2::decode(&name, &bytes[..cut]), None, "cut {}", cut);
        }
        for bit in 0..bytes.len() * 8 {
            let mut flipped = bytes.clone();
            flipped[bit / 8] ^= 1 << (bit % 8);
            prop_assert_eq!(ManifestV2::decode(&name, &flipped), None, "bit {}", bit);
        }
    }
}

// ---- crafted rule violations -----------------------------------------------------------------

/// A small valid manifest: system, one full-state table, one LSM table with two levels, and two
/// derived entries.
fn base() -> ManifestV2 {
    let run = |id: u64, min_ts: u64, max_ts: u64, min_key: &[u8], max_key: &[u8]| RunRef {
        file: FileRef {
            id: FileId(id),
            len: 100,
            footer_crc: 7,
        },
        entries: 3,
        data_bytes: 30,
        min_ts: Timestamp::new(min_ts),
        max_ts: Timestamp::new(max_ts),
        min_key: min_key.into(),
        max_key: max_key.into(),
    };
    let lsm = LsmEntry {
        indexes: Vec::new(),
        table: TableId::new(4),
        replay_from: Timestamp::new(20),
        next_sequence: 9,
        live_bytes: 500,
        rows: LsmTree {
            levels: vec![
                vec![run(3, 15, 20, b"b", b"x"), run(4, 1, 14, b"a", b"z")],
                vec![run(5, 1, 5, b"a", b"c"), run(6, 1, 5, b"d", b"f")],
            ],
        },
    };
    ManifestV2 {
        n: 5,
        checkpoint_ts: Timestamp::new(10),
        next_file_id: FileId(100),
        system: SystemEntry {
            replay_from: Timestamp::new(10),
            file: Some(FileRef {
                id: FileId(1),
                len: 48,
                footer_crc: 1,
            }),
        },
        tables: BTreeMap::from([
            (
                TableId::new(2),
                TableComponent::FullState(FullStateEntry {
                    table: TableId::new(2),
                    replay_from: Timestamp::new(8),
                    next_sequence: 4,
                    file: Some(FileRef {
                        id: FileId(2),
                        len: 48,
                        footer_crc: 2,
                    }),
                }),
            ),
            (TableId::new(4), TableComponent::Lsm(lsm)),
        ]),
        derived: BTreeMap::from([
            (
                RepKey::Index(IndexId::new(1)),
                DerivedState::RebuildRequired,
            ),
            (
                RepKey::Index(IndexId::new(2)),
                DerivedState::RebuildRequired,
            ),
        ]),
        index_segments: BTreeMap::new(),
        blobs: BTreeMap::new(),
    }
}

/// The fixed part and the entries of a serialized manifest.
struct Parts {
    fixed: Vec<u8>,
    entries: Vec<(u8, u8, Vec<u8>)>,
}

fn split(m: &ManifestV2) -> Parts {
    let bytes = m.serialize(SALT);
    let fixed = bytes[..FIXED_LEN].to_vec();
    let mut r = Reader::new(&bytes[FIXED_LEN..bytes.len() - 4]);
    let mut entries = Vec::new();
    while r.remaining() > 0 {
        let kind = r.u8().unwrap();
        let version = r.u8().unwrap();
        let len = r.u32().unwrap() as usize;
        entries.push((kind, version, r.bytes(len).unwrap().to_vec()));
    }
    Parts { fixed, entries }
}

/// Reassembles parts with `entry_count = entries.len()` and a valid CRC.
fn join(p: &Parts) -> Vec<u8> {
    let mut w = Writer::new();
    w.raw(&p.fixed[..FIXED_LEN - 4]);
    w.len(p.entries.len());
    for (kind, version, body) in &p.entries {
        put_entry(&mut w, *kind, *version, body);
    }
    seal(w)
}

fn resealed(mut bytes: Vec<u8>) -> Vec<u8> {
    bytes.truncate(bytes.len() - 4);
    let crc = crate::crc32c(&bytes);
    bytes.extend_from_slice(&crc.to_le_bytes());
    bytes
}

#[track_caller]
fn rejects(bytes: &[u8], rule: &str) {
    let name = manifest_name(5);
    match ManifestV2::decode_checked(&name, bytes) {
        Ok(_) => panic!("accepted; expected {rule:?}"),
        Err(e) => {
            let msg = e.to_string();
            assert!(msg.contains(rule), "rule {msg:?}, expected {rule:?}");
        }
    }
    assert_eq!(ManifestV2::decode(&name, bytes), None);
}

/// Serializes a manifest that breaks an in-memory rule, bypassing `encode`'s check.
#[track_caller]
fn rejects_struct(m: &ManifestV2, rule: &str) {
    let err = m.encode(SALT).expect_err("encode must refuse").to_string();
    assert!(err.contains(rule), "encode rule {err:?}, expected {rule:?}");
    rejects(&m.serialize(SALT), rule);
}

fn lsm_mut(m: &mut ManifestV2) -> &mut LsmEntry {
    match m.tables.get_mut(&TableId::new(4)) {
        Some(TableComponent::Lsm(e)) => e,
        _ => unreachable!(),
    }
}

#[test]
fn base_is_valid() {
    let m = base();
    let bytes = m.encode(SALT).unwrap();
    assert_eq!(
        ManifestV2::decode_checked(&manifest_name(5), &bytes),
        Ok(m.clone())
    );
    let p = split(&m);
    assert_eq!(join(&p), bytes);
    assert_eq!(p.entries.len(), 5);
    assert_eq!(m.min_replay_from(), Timestamp::new(8));
    let ids: Vec<u64> = m.files().map(|(_, f)| f.id.0).collect();
    assert_eq!(ids, [1, 2, 3, 4, 5, 6]);
    let kinds: Vec<FileKind> = m.files().map(|(k, _)| k).collect();
    assert_eq!(
        kinds,
        [
            FileKind::System,
            FileKind::Table,
            FileKind::Run,
            FileKind::Run,
            FileKind::Run,
            FileKind::Run
        ]
    );
}

#[test]
fn byte_level_rules_are_named() {
    let m = base();
    let good = m.encode(SALT).unwrap();

    rejects(&vec![0; MAX_MANIFEST_LEN + 1], "above 64 MiB");
    rejects(&good[..FIXED_LEN], "torn");
    rejects(&good[..3], "torn: no manifest magic");
    let mut bad = good.clone();
    bad[0] = b'X';
    rejects(&resealed(bad), "torn: no manifest magic");
    let mut bad = good.clone();
    *bad.last_mut().unwrap() ^= 1;
    rejects(&bad, "CRC mismatch");
    // A format byte 1–9 or above 10 is refused on the magic alone, its CRC valid or
    // not; 0 only with a valid CRC over the whole file, else it is torn
    // (`unknown_versions_are_unsupported_not_invalid`).
    for format in [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 11, 255] {
        let mut bad = good.clone();
        bad[7] = format;
        if format == 0 {
            rejects(&bad, "torn or CRC mismatch");
        } else {
            rejects(&bad, &format!("manifest format {format}, "));
        }
        rejects(&resealed(bad), &format!("manifest format {format}, "));
    }
    assert_eq!(
        ManifestV2::decode_checked(&manifest_name(6), &good)
            .unwrap_err()
            .to_string(),
        "snapshot: number 5 differs from the name \"MANIFEST-00000000000000000006\""
    );

    let mut p = split(&m);
    p.entries[1].0 = 8;
    rejects(&join(&p), "entry 1: unknown kind 8");
    let mut p = split(&m);
    p.entries[1].1 = 2;
    rejects(&join(&p), "entry 1: unknown kind_version 2 of kind 2");
    let mut p = split(&m);
    p.entries[2].2.push(0);
    rejects(&join(&p), "entry 2: body not consumed exactly");
    let mut p = split(&m);
    p.entries[4].2.pop();
    rejects(&join(&p), "entry 4: unexpected end of input");
    // body_len past the end: the last entry claims one byte more. Format 8 finds the
    // snapshot's end by its framing, so this is a torn snapshot (no room for its CRC).
    let mut bad = good.clone();
    bad.truncate(bad.len() - 4);
    let last = split(&m).entries[4].2.len();
    let at = bad.len() - last - 4;
    bad[at..at + 4].copy_from_slice(&(last as u32 + 1).to_le_bytes());
    rejects(
        &seal_raw(bad.clone()),
        "torn: no room for the snapshot's CRC",
    );
    // Five bytes more: the body itself runs past the file.
    bad[at..at + 4].copy_from_slice(&(last as u32 + 5).to_le_bytes());
    rejects(&seal_raw(bad), "torn: entry 4: body_len exceeds the file");
    // entry_count one less than the entries present: the snapshot ends before the last entry,
    // whose bytes are not its CRC (and are no edit frame).
    let mut bad = good.clone();
    bad[40..44].copy_from_slice(&4u32.to_le_bytes());
    rejects(&resealed(bad), "torn or CRC mismatch");
    // entry_count above the entries' framing.
    let mut bad = good.clone();
    bad[40..44].copy_from_slice(&u32::MAX.to_le_bytes());
    rejects(&resealed(bad), "torn: entry_count exceeds the file");

    // System entry: missing, not first, twice.
    let mut p = split(&m);
    p.entries.clear();
    rejects(&join(&p), "system entry missing");
    let mut p = split(&m);
    p.entries.swap(0, 1);
    rejects(&join(&p), "entry 0: system entry not first");
    let mut p = split(&m);
    p.entries.retain(|e| e.0 != KIND_SYSTEM);
    rejects(&join(&p), "system entry not first");
    let mut p = split(&m);
    let sys = p.entries[0].clone();
    p.entries.insert(1, sys);
    rejects(&join(&p), "entry 1: more than one system entry");

    // Order of tables and derived entries.
    let mut p = split(&m);
    p.entries.swap(1, 2);
    rejects(
        &join(&p),
        "entry 2: table entries not strictly ascending by table id",
    );
    let mut p = split(&m);
    let t = p.entries[1].clone();
    p.entries.insert(2, t);
    rejects(
        &join(&p),
        "entry 2: table entries not strictly ascending by table id",
    );
    let mut p = split(&m);
    p.entries.swap(3, 4);
    rejects(
        &join(&p),
        "entry 4: derived entries not strictly ascending by (rep, id)",
    );
    let mut p = split(&m);
    let d = p.entries[3].clone();
    p.entries.insert(4, d);
    rejects(
        &join(&p),
        "entry 4: derived entries not strictly ascending by (rep, id)",
    );
    let mut p = split(&m);
    let t = p.entries.remove(2);
    p.entries.push(t);
    rejects(&join(&p), "entry 4: table entry after a derived entry");
    let mut p = split(&m);
    p.entries[3].2[0] = 3;
    rejects(&join(&p), "entry 3: derived entry: unknown rep 3");
    // rep 1 (a removed column projection, ADR-0035) is a broken rule.
    let mut p = split(&m);
    p.entries[3].2[0] = 1;
    rejects(
        &join(&p),
        "entry 3: derived entry: rep 1 (removed column projection, ADR-0035)",
    );
    assert!(matches!(
        ManifestV2::decode_outcome(&manifest_name(5), &join(&p)),
        ManifestDecode::Corrupted(_)
    ));
    let mut p = split(&m);
    p.entries[3].2[5] = 0;
    rejects(&join(&p), "entry 3: derived entry: unknown state 0");

    // A level count outside 1..=7 cannot be built through `LsmTree` encoding of the struct for
    // 8+ levels in the reader (it stops at the count): patch the byte.
    let mut p = split(&m);
    let lsm_body = &mut p.entries[2].2;
    let level_count_at = 4 + 8 + 8 + 8;
    assert_eq!(lsm_body[level_count_at], 2);
    lsm_body[level_count_at] = 0;
    rejects(
        &join(&p),
        "LSM table 4 rows tree: level_count 0 outside 1..=7",
    );
    let mut p = split(&m);
    p.entries[2].2[level_count_at] = 8;
    rejects(
        &join(&p),
        "LSM table 4 rows tree: level_count 8 outside 1..=7",
    );
}

fn seal_raw(bytes: Vec<u8>) -> Vec<u8> {
    let crc = crate::crc32c(&bytes);
    let mut out = bytes;
    out.extend_from_slice(&crc.to_le_bytes());
    out
}

#[test]
fn structural_rules_are_named() {
    let mut m = base();
    m.system.replay_from = Timestamp::new(9);
    rejects_struct(&m, "system replay_from 9 differs from checkpoint_ts 10");

    // Review 13a-2.1: entries without a file are never encoded, and id 0 is invalid.
    let mut m = base();
    m.system.file = None;
    assert_eq!(
        m.encode(SALT).unwrap_err().to_string(),
        "system entry without a file"
    );
    rejects(&m.serialize(SALT), "file id 0");
    let mut m = base();
    if let Some(TableComponent::FullState(e)) = m.tables.get_mut(&TableId::new(2)) {
        e.file = None;
    }
    assert_eq!(
        m.encode(SALT).unwrap_err().to_string(),
        "full-state entry of table 2 without a file"
    );
    rejects(&m.serialize(SALT), "file id 0");
    let mut m = base();
    m.system.file = Some(NO_FILE);
    rejects_struct(&m, "file id 0");
    let mut m = base();
    lsm_mut(&mut m).rows.levels[1][0].file.id = FileId(0);
    rejects_struct(&m, "file id 0");

    let mut m = base();
    m.next_file_id = FileId(6);
    rejects_struct(&m, "file id 6 not below next_file_id 6");
    let mut m = base();
    let dup = lsm_mut(&mut base()).rows.levels[0][0].clone();
    lsm_mut(&mut m).indexes.push(IndexTreeEntry {
        index: IndexId::new(1),
        state: IndexTreeState::Backfilled,
        tree: LsmTree {
            levels: vec![vec![dup]],
        },
    });
    rejects_struct(&m, "file id 3 referenced twice");
    let mut m = base();
    if let Some(TableComponent::FullState(e)) = m.tables.get_mut(&TableId::new(2)) {
        e.file.as_mut().unwrap().id = FileId(1);
    }
    rejects_struct(&m, "file id 1 referenced twice");

    // LSM trees.
    let mut m = base();
    lsm_mut(&mut m).rows.levels[0].swap(0, 1);
    rejects_struct(&m, "LSM table 4 rows tree: level 0: max_ts increases");
    let mut m = base();
    lsm_mut(&mut m).rows.levels[1].swap(0, 1);
    rejects_struct(
        &m,
        "LSM table 4 rows tree: level 1: runs not sorted by key or overlapping",
    );
    let mut m = base();
    lsm_mut(&mut m).rows.levels[1][0].max_key = b"d".as_slice().into();
    rejects_struct(
        &m,
        "LSM table 4 rows tree: level 1: runs not sorted by key or overlapping",
    );
    let mut m = base();
    lsm_mut(&mut m).rows.levels[1][1].min_key = b"g".as_slice().into();
    rejects_struct(
        &m,
        "LSM table 4 rows tree: level 1: run 6 min_key above max_key",
    );
    let mut m = base();
    lsm_mut(&mut m).rows.levels[0][1].min_ts = Timestamp::new(15);
    rejects_struct(
        &m,
        "LSM table 4 rows tree: level 0: run 4 min_ts above max_ts",
    );
    let mut m = base();
    lsm_mut(&mut m).replay_from = Timestamp::new(19);
    rejects_struct(
        &m,
        "LSM table 4 rows tree: level 0: run 3 max_ts above replay_from",
    );
    let mut m = base();
    lsm_mut(&mut m).rows.levels.clear();
    rejects_struct(&m, "LSM table 4 rows tree: level_count 0 outside 1..=7");
    let mut m = base();
    lsm_mut(&mut m).rows.levels = vec![Vec::new(); 8];
    rejects_struct(&m, "LSM table 4 rows tree: level_count 8 outside 1..=7");
    let mut m = base();
    lsm_mut(&mut m).replay_from = Timestamp::new(u64::MAX);
    rejects_struct(&m, "table 4 replay_from at u64::MAX cannot advance");

    // Empty and equal keys are valid; a full-state `replay_from` above `checkpoint_ts` too
    // (13b flushes raise LSM entries past it; no rule bounds it).
    let mut m = base();
    lsm_mut(&mut m).rows.levels[1][0].min_key = Box::default();
    lsm_mut(&mut m).rows.levels[1][1].min_key = b"f".as_slice().into();
    let bytes = m.encode(SALT).unwrap();
    assert_eq!(ManifestV2::decode(&manifest_name(5), &bytes), Some(m));
}

#[test]
fn newest_valid_manifest_skips_only_torn_files() {
    let vfs = SimVfs::new(0);
    let write = |n: u64, bytes: &[u8]| {
        let mut f = vfs.create(&manifest_name(n)).unwrap();
        f.append(bytes).unwrap();
    };
    // 1: an older format (the format byte patched, refused on the magic alone).
    let mut v1 = base();
    v1.n = 1;
    let mut v1 = v1.encode(SALT).unwrap();
    v1[7] = 1;
    write(1, &v1);
    let mut v2 = base();
    v2.n = 2;
    write(2, &v2.encode(SALT).unwrap());
    // 3: valid CRC, broken rule; 4: torn.
    let mut broken = base();
    broken.n = 3;
    broken.next_file_id = FileId(2);
    write(3, &broken.serialize(SALT));
    let mut torn = base();
    torn.n = 4;
    let bytes = torn.encode(SALT).unwrap();
    write(4, &bytes[..bytes.len() - 1]);

    let found = |vfs: &SimVfs| newest_valid_manifest(vfs, &vfs.list().unwrap()).unwrap();
    // The CRC-valid broken snapshot is corruption, not a fallback.
    match newest_valid_manifest(&vfs, &vfs.list().unwrap()) {
        Err(Error::CheckpointCorrupted { file, reason }) => {
            assert_eq!(file, manifest_name(3));
            assert!(reason.contains("not below next_file_id"), "{reason}");
        }
        other => panic!("expected CheckpointCorrupted, got {other:?}"),
    }
    vfs.remove(&manifest_name(3)).unwrap();
    // The torn 4 falls back to 2.
    let m = found(&vfs).unwrap();
    assert_eq!(m, v2.clone());
    assert_eq!((m.n, m.checkpoint_ts), (2, Timestamp::new(10)));
    vfs.remove(&manifest_name(2)).unwrap();
    // An older format is refused, never chosen or skipped.
    match newest_valid_manifest(&vfs, &vfs.list().unwrap()) {
        Err(Error::UnsupportedFormat {
            file,
            kind: FormatKind::Manifest,
            found: 1,
            expected: 10,
        }) => assert_eq!(file, manifest_name(1)),
        other => panic!("expected UnsupportedFormat, got {other:?}"),
    }
    vfs.remove(&manifest_name(1)).unwrap();
    assert_eq!(found(&vfs), None);
}

/// A fixed manifest with large keys (1 000 and 1 500 bytes): every truncation and bit flip is
/// rejected (the proptest above draws large keys only sometimes).
#[test]
fn large_key_manifest_rejects_truncations_and_bit_flips() {
    let mut m = base();
    lsm_mut(&mut m).rows.levels[1][0].min_key = vec![b'a'; 1_000].into();
    lsm_mut(&mut m).rows.levels[1][1].max_key = vec![b'f'; 1_500].into();
    let bytes = m.encode(SALT).unwrap();
    assert!(bytes.len() > 2_500);
    let name = manifest_name(5);
    assert_eq!(ManifestV2::decode(&name, &bytes), Some(m));
    for cut in 0..bytes.len() {
        assert_eq!(ManifestV2::decode(&name, &bytes[..cut]), None, "cut {cut}");
    }
    for bit in 0..bytes.len() * 8 {
        let mut flipped = bytes.clone();
        flipped[bit / 8] ^= 1 << (bit % 8);
        assert_eq!(ManifestV2::decode(&name, &flipped), None, "bit {bit}");
    }
}

/// A file above 64 MiB is never written (a roll comes first), so it is corruption,
/// reported unread, not a fallback.
#[test]
fn slow_oversized_manifest_is_corruption_unread() {
    let vfs = SimVfs::new(0);
    let m = base();
    let mut f = vfs.create(&manifest_name(5)).unwrap();
    f.append(&m.encode(SALT).unwrap()).unwrap();
    // A CRC-valid file above 64 MiB: the valid bytes followed by padding, resealed.
    let mut big = base();
    big.n = 6;
    let mut bytes = big.encode(SALT).unwrap();
    bytes.resize(MAX_MANIFEST_LEN + 1, 0);
    let bytes = resealed(bytes);
    let mut f = vfs.create(&manifest_name(6)).unwrap();
    f.append(&bytes).unwrap();
    assert!(matches!(
        newest_valid_manifest(&vfs, &vfs.list().unwrap()),
        Err(Error::CheckpointCorrupted { file, reason })
            if file == manifest_name(6) && reason.contains("above 64 MiB")
    ));
    assert!(matches!(
        ManifestV2::decode_outcome(&manifest_name(6), &bytes),
        ManifestDecode::Corrupted(r) if r.contains("above 64 MiB")
    ));
    vfs.remove(&manifest_name(6)).unwrap();
    assert_eq!(
        newest_valid_manifest(&vfs, &vfs.list().unwrap()).unwrap(),
        Some(m)
    );
}

/// The manifest magic with a format byte 1–7 or above 8 is `UnsupportedFormat` on the
/// magic alone, its CRC valid or not (older formats included: never a fallback), and with
/// format byte 0 only when the CRC over the whole file is valid (else torn); a CRC-valid
/// format 8 snapshot with an unknown entry kind or `kind_version` (a newer
/// binary's) is `Unsupported`. Both are unsupported, not invalid: `newest_valid_manifest` fails
/// instead of falling back.
#[test]
fn unknown_versions_are_unsupported_not_invalid() {
    let m = base();
    let good = m.encode(SALT).unwrap();
    let name = manifest_name(5);
    assert_eq!(good[..8], MANIFEST_V10_MAGIC);
    let mut cases: Vec<(Vec<u8>, Error)> = Vec::new();
    let format = |f: u8| Error::UnsupportedFormat {
        file: name.clone(),
        kind: FormatKind::Manifest,
        found: u32::from(f),
        expected: 10,
    };
    for found in [0u8, 1, 2, 3, 4, 5, 6, 7, 8, 9, 11, 200, 255] {
        let mut patched = good.clone();
        patched[7] = found;
        // Byte 7 = 0 keeps the CRC-first rule: only a CRC-valid file is unsupported (below).
        if found != 0 {
            cases.push((patched.clone(), format(found)));
        }
        cases.push((resealed(patched), format(found)));
    }
    for found in [0u8, 1, 8] {
        let mut patched = good.clone();
        patched[..7].copy_from_slice(b"NXMAN\0\0");
        patched[7] = found;
        if found != 0 {
            cases.push((patched.clone(), format(found)));
        }
        cases.push((resealed(patched), format(found)));
    }
    let newer = |reason: &str| Error::Unsupported {
        message: format!("{name} was written by a newer binary: {reason}"),
    };
    let mut p = split(&m);
    p.entries[2].1 = 2;
    cases.push((join(&p), newer("entry 2: unknown kind_version 2 of kind 3")));
    let mut p = split(&m);
    p.entries[4].0 = 9;
    cases.push((join(&p), newer("entry 4: unknown kind 9")));
    // Kind 7 is known; the next kind is a newer binary's.
    let mut p = split(&m);
    p.entries[4].0 = 8;
    cases.push((join(&p), newer("entry 4: unknown kind 8")));
    // A derived entry with an unknown `rep` (kind 4 or 5) or an unknown kind 4 `state` is a
    // newer binary's too.
    let mut p = split(&m);
    p.entries[3].2[0] = 3;
    cases.push((join(&p), newer("entry 3: derived entry: unknown rep 3")));
    let mut p = split(&m);
    p.entries[3].2[5] = 2;
    cases.push((join(&p), newer("entry 3: derived entry: unknown state 2")));
    let mp = with_persisted();
    let mut p = split(&mp);
    assert_eq!(p.entries[3].0, 5, "a kind 5 entry");
    p.entries[3].2[0] = 0;
    cases.push((join(&p), newer("entry 3: derived entry: unknown rep 0")));
    for (bytes, error) in &cases {
        assert_eq!(
            ManifestV2::decode_outcome(&name, bytes),
            ManifestDecode::Unsupported(error.clone())
        );
        assert_eq!(ManifestV2::decode(&name, bytes), None);
        let vfs = SimVfs::new(0);
        let mut older = base();
        older.n = 4;
        let mut f = vfs.create(&manifest_name(4)).unwrap();
        f.append(&older.encode(SALT).unwrap()).unwrap();
        let mut f = vfs.create(&name).unwrap();
        f.append(bytes).unwrap();
        // A torn newer file does not hide it.
        let mut f = vfs.create(&manifest_name(6)).unwrap();
        f.append(&good[..20]).unwrap();
        assert_eq!(
            newest_valid_manifest(&vfs, &vfs.list().unwrap()).as_ref(),
            Err(error)
        );
    }
    // A CRC failure or broken rule is still invalid (fallback).
    let mut bad = good.clone();
    bad[40] ^= 1;
    assert!(matches!(
        ManifestV2::decode_outcome(&name, &bad),
        ManifestDecode::Invalid(_)
    ));
    // Byte 7 = 0 with an invalid CRC over the whole file is torn (the
    // magic's bytes 5 and 6 are zero, so the magic's first bytes followed by zeros look like
    // it): the real file patched, and the magic's first five bytes followed by zeros.
    let mut zero = good.clone();
    zero[7] = 0;
    let mut cases = vec![zero];
    for len in [8, 9, 12, 512, good.len()] {
        let mut bytes = MANIFEST_V10_MAGIC[..5].to_vec();
        bytes.resize(len, 0);
        cases.push(bytes);
    }
    for bytes in &cases {
        assert_eq!(
            ManifestV2::decode_outcome(&name, bytes),
            ManifestDecode::Invalid("torn or CRC mismatch".to_owned()),
            "{} bytes",
            bytes.len()
        );
    }
    assert_eq!(
        ManifestV2::decode_outcome(&name, &good),
        ManifestDecode::Valid(m)
    );
}

// ---- kind 5: persisted derived entries -------------------------------------------------------

fn persisted(at: u64, id: u64) -> DerivedState {
    DerivedState::Persisted(DerivedEntry {
        replay_from: Timestamp::new(at),
        file: FileRef {
            id: FileId(id),
            len: 80,
            footer_crc: 9,
        },
    })
}

/// `base()` with index 1 persisted at 6 (file 7) and index 3 persisted at 10 (file 8): derived
/// entries of kinds 5, 4, 5 in key order (entries 3, 4, 5).
fn with_persisted() -> ManifestV2 {
    let mut m = base();
    m.derived
        .insert(RepKey::Index(IndexId::new(1)), persisted(6, 7));
    m.derived
        .insert(RepKey::Index(IndexId::new(3)), persisted(10, 8));
    m
}

fn derived_mut(m: &mut ManifestV2, key: RepKey) -> &mut DerivedEntry {
    match m.derived.get_mut(&key) {
        Some(DerivedState::Persisted(e)) => e,
        _ => unreachable!(),
    }
}

const P1: RepKey = RepKey::Index(IndexId::new(1));
const I3: RepKey = RepKey::Index(IndexId::new(3));

/// Kind 5 entries round-trip beside kind 4; their body is `rep | id | replay_from | FileRef`;
/// `min_replay_from` and `files()` include them, kind 4 entries stay out of both.
#[test]
fn persisted_entries_encode_and_hold_the_wal() {
    let m = with_persisted();
    let bytes = m.encode(SALT).unwrap();
    assert_eq!(
        ManifestV2::decode_checked(&manifest_name(5), &bytes),
        Ok(m.clone())
    );
    let p = split(&m);
    let kinds: Vec<u8> = p.entries.iter().map(|e| e.0).collect();
    assert_eq!(kinds, [1, 2, 3, 5, 4, 5]);
    let mut body = vec![2];
    body.extend_from_slice(&1u32.to_le_bytes());
    body.extend_from_slice(&6u64.to_le_bytes());
    body.extend_from_slice(&7u64.to_le_bytes());
    body.extend_from_slice(&80u64.to_le_bytes());
    body.extend_from_slice(&9u32.to_le_bytes());
    assert_eq!(p.entries[3], (5, 1, body));

    assert_eq!(base().min_replay_from(), Timestamp::new(8));
    assert_eq!(
        m.min_replay_from(),
        Timestamp::new(6),
        "index 1 holds the WAL"
    );
    assert_eq!(m.max_replay_from(), Timestamp::new(20), "the LSM table");
    let files: Vec<(FileKind, u64)> = m.files().map(|(k, f)| (k, f.id.0)).collect();
    assert_eq!(
        files[6..],
        [(FileKind::Index, 7), (FileKind::Index, 8)],
        "derived files after the table files"
    );
    assert_eq!(files.len(), 8);
    assert_eq!(
        m.persisted_derived().map(|(k, _)| k).collect::<Vec<_>>(),
        [P1, I3]
    );
    assert_eq!(DerivedState::RebuildRequired.replay_from(), None);
    assert_eq!(persisted(4, 1).replay_from(), Some(Timestamp::new(4)));
    // Both at `checkpoint_ts` (the most a derived entry may be) are valid.
    let mut at = with_persisted();
    derived_mut(&mut at, P1).replay_from = Timestamp::new(10);
    assert_eq!(at.min_replay_from(), Timestamp::new(8));
    assert!(at.encode(SALT).is_ok());
}

/// A 13b manifest (derived entries kind 4 only, body `rep | id | state = 1`) decodes unchanged,
/// and its derived entries hold no WAL and name no files.
#[test]
fn a_13b_manifest_decodes_unchanged() {
    let m = base();
    let p = split(&m);
    // The 13b bytes of the two kind 4 entries, written out by hand.
    assert_eq!(p.entries[3], (4, 1, vec![2, 1, 0, 0, 0, 1]));
    assert_eq!(p.entries[4], (4, 1, vec![2, 2, 0, 0, 0, 1]));
    let decoded = ManifestV2::decode_checked(&manifest_name(5), &join(&p)).unwrap();
    assert_eq!(decoded, m);
    assert!(
        decoded
            .derived
            .values()
            .all(|s| *s == DerivedState::RebuildRequired)
    );
    assert_eq!(decoded.persisted_derived().count(), 0);
    assert_eq!(decoded.min_replay_from(), Timestamp::new(8));
    assert!(decoded.files().all(|(k, _)| !matches!(k, FileKind::Index)));
}

#[test]
fn persisted_rules_are_named() {
    // replay_from above checkpoint_ts (P3).
    let mut m = with_persisted();
    derived_mut(&mut m, P1).replay_from = Timestamp::new(11);
    rejects_struct(&m, "replay_from 11 above checkpoint_ts 10");
    // File id rules: id ≥ 1, below next_file_id, referenced once in the whole manifest.
    let mut m = with_persisted();
    derived_mut(&mut m, I3).file.id = FileId(0);
    rejects_struct(&m, "file id 0");
    let mut m = with_persisted();
    m.next_file_id = FileId(8);
    rejects_struct(&m, "file id 8 not below next_file_id 8");
    let mut m = with_persisted();
    derived_mut(&mut m, I3).file.id = FileId(1);
    rejects_struct(&m, "file id 1 referenced twice");
    let mut m = with_persisted();
    derived_mut(&mut m, I3).file.id = FileId(5);
    rejects_struct(&m, "file id 5 referenced twice");
    let mut m = with_persisted();
    derived_mut(&mut m, I3).file.id = FileId(7);
    rejects_struct(&m, "file id 7 referenced twice");

    // Kinds 4 and 5 share one ascending order, each key once.
    let m = with_persisted();
    let mut p = split(&m);
    p.entries.swap(3, 4);
    rejects(
        &join(&p),
        "entry 4: derived entries not strictly ascending by (rep, id)",
    );
    let mut p = split(&m);
    p.entries.swap(4, 5);
    rejects(
        &join(&p),
        "entry 5: derived entries not strictly ascending by (rep, id)",
    );
    let mut p = split(&m);
    // A kind 4 entry for persisted index 1 right after its kind 5 entry.
    p.entries.insert(4, (4, 1, vec![2, 1, 0, 0, 0, 1]));
    rejects(
        &join(&p),
        "entry 4: derived entries not strictly ascending by (rep, id)",
    );
    let mut p = split(&m);
    let t = p.entries.remove(1);
    p.entries.push(t);
    rejects(&join(&p), "entry 5: table entry after a derived entry");
    // Body framing and fields.
    let mut p = split(&m);
    p.entries[3].2.push(0);
    rejects(&join(&p), "entry 3: body not consumed exactly");
    let mut p = split(&m);
    p.entries[3].2.pop();
    rejects(&join(&p), "entry 3: unexpected end of input");
    let mut p = split(&m);
    p.entries[3].2[0] = 3;
    rejects(&join(&p), "entry 3: derived entry: unknown rep 3");
    let mut p = split(&m);
    p.entries[4].0 = 5;
    rejects(&join(&p), "entry 4: unexpected end of input");
    let mut p = split(&m);
    p.entries[3].0 = 4;
    rejects(&join(&p), "entry 3: derived entry: unknown state 6");
    // Every truncation and bit flip of a manifest with kind 5 entries is rejected.
    let bytes = m.encode(SALT).unwrap();
    let name = manifest_name(5);
    for cut in 0..bytes.len() {
        assert_eq!(ManifestV2::decode(&name, &bytes[..cut]), None, "cut {cut}");
    }
    for bit in 0..bytes.len() * 8 {
        let mut flipped = bytes.clone();
        flipped[bit / 8] ^= 1 << (bit % 8);
        assert_eq!(ManifestV2::decode(&name, &flipped), None, "bit {bit}");
    }
}

// ---- edits -----------------------------------------------------------------------------------

fn run_ref(id: u64, min_ts: u64, max_ts: u64) -> RunRef {
    RunRef {
        file: FileRef {
            id: FileId(id),
            len: 64,
            footer_crc: 0,
        },
        entries: 1,
        data_bytes: 1,
        min_ts: Timestamp::new(min_ts),
        max_ts: Timestamp::new(max_ts),
        min_key: b"k".as_slice().into(),
        max_key: b"k".as_slice().into(),
    }
}

#[test]
fn edits_apply_to_the_current_entry() {
    let t = TableId::new(4);
    let full = TableComponent::FullState(FullStateEntry {
        table: t,
        replay_from: Timestamp::new(5),
        next_sequence: 7,
        file: Some(FileRef {
            id: FileId(9),
            len: 48,
            footer_crc: 0,
        }),
    });

    // Replace: full-state only, same table, never over an LSM entry.
    let edit = ComponentEdit::Replace(full.clone());
    assert_eq!(edit.apply(t, None), Ok(full.clone()));
    assert_eq!(edit.apply(t, Some(&full)), Ok(full.clone()));
    assert!(edit.apply(TableId::new(5), None).is_err());
    // 13b: an LSM entry is created only by a `Replace(Lsm)` on a missing entry.
    let idx2 = IndexId::new(2);
    let lsm = TableComponent::Lsm(LsmEntry {
        indexes: vec![IndexTreeEntry {
            index: idx2,
            state: IndexTreeState::Backfilled,
            tree: LsmTree::default(),
        }],
        table: t,
        replay_from: Timestamp::ZERO,
        next_sequence: 0,
        live_bytes: 0,
        rows: LsmTree::default(),
    });
    assert_eq!(
        ComponentEdit::Replace(lsm.clone()).apply(t, None),
        Ok(lsm.clone())
    );
    assert!(edit.apply(t, Some(&lsm)).is_err());
    assert!(
        ComponentEdit::Replace(lsm.clone())
            .apply(t, Some(&lsm))
            .unwrap_err()
            .to_string()
            .contains("Replace of LSM table")
    );
    assert!(
        ComponentEdit::Replace(lsm.clone())
            .apply(t, Some(&full))
            .unwrap_err()
            .to_string()
            .contains("over an existing entry")
    );
    assert!(
        ComponentEdit::AddL0Runs {
            indexes: Vec::new(),
            runs: vec![],
            ts: Timestamp::new(3),
            next_sequence: 1,
            live_bytes: 0,
        }
        .apply(t, None)
        .unwrap_err()
        .to_string()
        .contains("without an entry")
    );

    // RaiseReplayFrom: max of both fields, files kept; needs an entry.
    let raise = |ts, next_sequence| ComponentEdit::RaiseReplayFrom {
        ts: Timestamp::new(ts),
        next_sequence,
    };
    let raised = raise(8, 6).apply(t, Some(&full)).unwrap();
    assert_eq!(raised.replay_from(), Timestamp::new(8));
    assert_eq!(raised.next_sequence(), 7);
    assert_eq!(
        raised.files().map(|(_, f)| f).collect::<Vec<_>>(),
        full.files().map(|(_, f)| f).collect::<Vec<_>>()
    );
    let lowered = raise(2, 9).apply(t, Some(&full)).unwrap();
    assert_eq!(
        (lowered.replay_from(), lowered.next_sequence()),
        (Timestamp::new(5), 9)
    );
    assert!(raise(8, 6).apply(t, None).is_err());

    // AddL0Runs on the created entry: runs listed oldest first end up newest first; a later
    // edit goes in front of the earlier one.
    let add = |rows: Vec<RunRef>, idx_runs: Vec<RunRef>, ts| ComponentEdit::AddL0Runs {
        indexes: vec![(idx2, IndexTreeState::Backfilled)],
        runs: (rows.into_iter().map(|r| (LsmTreeKind::Rows, r)))
            .chain(idx_runs.into_iter().map(|r| (LsmTreeKind::Index(idx2), r)))
            .collect(),
        ts: Timestamp::new(ts),
        next_sequence: ts * 10,
        live_bytes: ts * 100,
    };
    let first = add(
        vec![run_ref(1, 1, 3), run_ref(2, 4, 4)],
        vec![run_ref(3, 2, 4)],
        4,
    )
    .apply(t, Some(&lsm))
    .unwrap();
    let second = add(vec![run_ref(4, 5, 6)], vec![], 6)
        .apply(t, Some(&first))
        .unwrap();
    let TableComponent::Lsm(e) = &second else {
        panic!("not LSM")
    };
    let ids = |level: &[RunRef]| level.iter().map(|r| r.file.id.0).collect::<Vec<_>>();
    assert_eq!(ids(&e.rows.levels[0]), [4, 2, 1]);
    assert_eq!(ids(&e.indexes[0].tree.levels[0]), [3]);
    assert_eq!(
        (e.replay_from, e.next_sequence, e.live_bytes),
        (Timestamp::new(6), 60, 600)
    );
    assert!(raise(9, 0).apply(t, Some(&second)).is_ok());
    // Added runs must lie in `(replay_from, ts]` and `ts ≥ replay_from`; L0 runs never go to
    // full-state.
    let err = |edit: ComponentEdit, current: &TableComponent| {
        edit.apply(t, Some(current)).unwrap_err().to_string()
    };
    assert!(err(add(vec![run_ref(5, 7, 7)], vec![], 6), &second).contains("max_ts 7 above 6"));
    assert!(err(add(vec![], vec![run_ref(5, 7, 8)], 7), &second).contains("max_ts 8 above 7"));
    assert!(
        err(add(vec![run_ref(5, 7, 7)], vec![], 5), &second)
            .contains("at 5 below its replay_from 6")
    );
    assert_eq!(
        add(vec![], vec![], 5).apply(t, Some(&second)),
        Ok(second.clone())
    );
    assert!(
        err(add(vec![run_ref(5, 6, 7)], vec![], 7), &second)
            .contains("min_ts 6 not above replay_from 6")
    );
    assert!(
        err(add(vec![], vec![run_ref(5, 2, 7)], 7), &second)
            .contains("min_ts 2 not above replay_from 6")
    );
    assert!(
        add(vec![run_ref(5, 7, 7)], vec![], 7)
            .apply(t, Some(&second))
            .is_ok()
    );
    assert!(add(vec![], vec![], 6).apply(t, Some(&second)).is_ok());
    assert!(err(add(vec![run_ref(5, 1, 3)], vec![], 6), &full).contains("full-state"));
    // Runs the entry already names are skipped (a flush install named them between a
    // checkpoint's write and its install); below `replay_from` with nothing left to add the
    // edit keeps `replay_from`, `next_sequence` and `live_bytes`.
    let stale = add(vec![run_ref(2, 4, 4)], vec![run_ref(3, 2, 4)], 4)
        .apply(t, Some(&second))
        .unwrap();
    assert_eq!(stale, second);
    let mixed = add(vec![run_ref(4, 5, 6), run_ref(6, 7, 8)], vec![], 8)
        .apply(t, Some(&second))
        .unwrap();
    let TableComponent::Lsm(m) = &mixed else {
        panic!("not LSM")
    };
    assert_eq!(ids(&m.rows.levels[0]), [6, 4, 2, 1]);
    assert_eq!((m.replay_from, m.live_bytes), (Timestamp::new(8), 800));
    assert!(
        err(
            add(vec![run_ref(4, 5, 6), run_ref(7, 7, 7)], vec![], 5),
            &second
        )
        .contains("at 5 below its replay_from 6")
    );

    // Review of 13b item 5: below `replay_from`, runs at or below it are covered by the
    // entry (a flush install named them, a compaction may have removed them since) and are
    // dropped, not re-added; a run above it still fails.
    assert_eq!(
        add(vec![run_ref(9, 5, 6)], vec![run_ref(8, 3, 5)], 5).apply(t, Some(&second)),
        Ok(second.clone())
    );
    // ApplyLevelEdit: removes inputs, adds outputs by key (levels ≥ 1) or at the first removed
    // level-0 place; stale and full-state edits are rejected; the other tree is untouched.
    let keyed = |id, min: &[u8], max: &[u8]| RunRef {
        min_key: min.into(),
        max_key: max.into(),
        ..run_ref(id, 1, 4)
    };
    let level_edit =
        |tree, removed: Vec<(usize, u64)>, level, added| ComponentEdit::ApplyLevelEdit {
            tree,
            removed: removed.into_iter().map(|(l, id)| (l, FileId(id))).collect(),
            level,
            added,
        };
    let compacted = level_edit(
        LsmTreeKind::Rows,
        vec![(0, 4), (0, 2), (0, 1)],
        1,
        vec![keyed(11, b"m", b"z"), keyed(10, b"a", b"l")],
    )
    .apply(t, Some(&second))
    .unwrap();
    let TableComponent::Lsm(c) = &compacted else {
        panic!("not LSM")
    };
    assert!(c.rows.levels[0].is_empty());
    assert_eq!(ids(&c.rows.levels[1]), [10, 11]);
    assert_eq!(c.indexes, e.indexes);
    assert_eq!(
        (c.replay_from, c.next_sequence, c.live_bytes),
        (e.replay_from, e.next_sequence, e.live_bytes)
    );
    let gc = level_edit(LsmTreeKind::Rows, vec![(0, 2)], 0, vec![run_ref(12, 4, 4)])
        .apply(t, Some(&second))
        .unwrap();
    let TableComponent::Lsm(g) = &gc else {
        panic!("not LSM")
    };
    assert_eq!(ids(&g.rows.levels[0]), [4, 12, 1]);
    let moved = level_edit(
        LsmTreeKind::Index(idx2),
        vec![(0, 3)],
        2,
        vec![run_ref(3, 2, 4)],
    )
    .apply(t, Some(&second))
    .unwrap();
    let TableComponent::Lsm(mv) = &moved else {
        panic!("not LSM")
    };
    assert_eq!(mv.indexes[0].tree.levels.len(), 3);
    assert_eq!(ids(&mv.indexes[0].tree.levels[2]), [3]);
    assert!(
        err(
            level_edit(LsmTreeKind::Index(idx2), vec![(0, 2)], 1, vec![]),
            &second
        )
        .contains("stale")
    );
    assert!(err(level_edit(LsmTreeKind::Rows, vec![], 7, vec![]), &second).contains("beyond"));
    assert!(err(level_edit(LsmTreeKind::Rows, vec![], 1, vec![]), &full).contains("full-state"));
    assert!(
        level_edit(LsmTreeKind::Rows, vec![], 1, vec![])
            .apply(t, None)
            .unwrap_err()
            .to_string()
            .contains("without an entry")
    );
    // The shape `rizzdb_lsm::Levels` builds is checked before an install: level 0 strictly
    // ordered by timestamps, no run named twice.
    assert!(
        level_edit(LsmTreeKind::Rows, vec![(0, 2)], 0, vec![run_ref(12, 3, 4)])
            .apply(t, Some(&second))
            .unwrap_err()
            .to_string()
            .contains("not above run 1")
    );
    assert!(
        level_edit(LsmTreeKind::Rows, vec![], 1, vec![run_ref(3, 2, 4)])
            .apply(t, Some(&second))
            .unwrap_err()
            .to_string()
            .contains("named twice")
    );

    // A result breaking a level rule (overlapping runs in level 1) is rejected.
    assert!(
        err(
            level_edit(
                LsmTreeKind::Rows,
                vec![],
                1,
                vec![keyed(10, b"a", b"m"), keyed(11, b"k", b"z")]
            ),
            &second
        )
        .contains("overlapping")
    );

    // The applied entries encode in a manifest.
    let m = ManifestV2 {
        n: 1,
        checkpoint_ts: Timestamp::ZERO,
        next_file_id: FileId(10),
        system: SystemEntry {
            replay_from: Timestamp::ZERO,
            file: Some(FileRef {
                id: FileId(8),
                len: 48,
                footer_crc: 0,
            }),
        },
        tables: BTreeMap::from([(t, second)]),
        derived: BTreeMap::new(),
        index_segments: BTreeMap::new(),
        blobs: BTreeMap::new(),
    };
    assert_eq!(
        ManifestV2::decode(&manifest_name(1), &m.encode(SALT).unwrap()),
        Some(m)
    );
}

#[test]
fn index_segments_round_trip_and_validation() {
    use crate::manifest::entries::{IndexSegmentFamily, IndexSegmentRef, IndexSegmentsEntry};

    let seg = |id: u64, is_base: bool, min_ts: u64, max_ts: u64, rows: u64| IndexSegmentRef {
        file: FileRef {
            id: FileId(id),
            len: 256,
            footer_crc: id as u32,
        },
        is_base,
        min_ts: Timestamp::new(min_ts),
        max_ts: Timestamp::new(max_ts),
        row_count: rows,
    };
    let mut m = base();
    m.index_segments.insert(
        IndexId::new(11),
        IndexSegmentsEntry {
            index: IndexId::new(11),
            table: TableId::new(4),
            family: IndexSegmentFamily::Bitmap,
            replay_from: Timestamp::new(7),
            base: Some(seg(20, true, 0, 5, 1000)),
            deltas: vec![seg(21, false, 6, 6, 15), seg(22, false, 7, 7, 8)],
        },
    );
    m.index_segments.insert(
        IndexId::new(12),
        IndexSegmentsEntry {
            index: IndexId::new(12),
            table: TableId::new(4),
            family: IndexSegmentFamily::JsonBitmap,
            replay_from: Timestamp::new(9),
            base: None,
            deltas: vec![seg(23, false, 1, 9, 5)],
        },
    );
    m.index_segments.insert(
        IndexId::new(13),
        IndexSegmentsEntry {
            index: IndexId::new(13),
            table: TableId::new(4),
            family: IndexSegmentFamily::Fulltext,
            replay_from: Timestamp::new(10),
            base: None,
            deltas: Vec::new(),
        },
    );

    let encoded = m.encode(SALT).expect("valid index_segments manifest");
    let decoded = ManifestV2::decode_checked(&manifest_name(m.n), &encoded).unwrap();
    assert_eq!(decoded, m);
    // min_replay_from picks up index 11's replay_from = 7 (below system 10 and table 8).
    assert_eq!(m.min_replay_from(), Timestamp::new(7));
    assert_eq!(m.max_replay_from(), Timestamp::new(20));
    let seg_files: Vec<FileId> = m
        .files()
        .filter(|(k, _)| *k == FileKind::IndexSegment)
        .map(|(_, f)| f.id)
        .collect();
    assert_eq!(
        seg_files,
        vec![FileId(20), FileId(21), FileId(22), FileId(23)]
    );

    // Validation: duplicate FileId across base and delta is rejected.
    let mut dup = m.clone();
    dup.index_segments
        .get_mut(&IndexId::new(11))
        .unwrap()
        .deltas[0]
        .file
        .id = FileId(20);
    assert!(dup.validate().is_err());

    // Validation: overlapping delta min_ts <= prev max_ts is rejected.
    let mut overlap = m.clone();
    overlap
        .index_segments
        .get_mut(&IndexId::new(11))
        .unwrap()
        .deltas[1]
        .min_ts = Timestamp::new(6);
    assert!(overlap.validate().is_err());

    // Unknown family tag in kind 6 entry is classified as NewerBinary (Unsupported).
    let mut p = split(&m);
    let idx6 = p.entries.iter().position(|(k, _, _)| *k == 6).unwrap();
    // Body layout: index(4) + table(4) + family(1)
    p.entries[idx6].2[8] = 9;
    let err = ManifestV2::decode_checked(&manifest_name(m.n), &join(&p))
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("written by a newer binary") && err.contains("unknown family 9"),
        "{err}"
    );
}

#[test]
fn blobs_round_trip_and_edits() {
    use crate::manifest::edit::{EditOp, ManifestEdit};
    use crate::manifest::entries::BlobEntry;

    let mut m = base();
    let b1 = BlobEntry {
        table: TableId::new(4),
        file: FileRef {
            id: FileId(30),
            len: 4096,
            footer_crc: 0x1122_3344,
        },
        created_ts: Timestamp::new(10),
    };
    let b2 = BlobEntry {
        table: TableId::new(4),
        file: FileRef {
            id: FileId(31),
            len: 8192,
            footer_crc: 0x5566_7788,
        },
        created_ts: Timestamp::new(11),
    };

    // Manifest with no blobs encodes cleanly without a KIND_BLOBS entry; adding blobs encodes
    // KIND_BLOBS and roundtrips through encode/decode_checked.
    let add = ManifestEdit::new(vec![EditOp::AddBlobs {
        blobs: vec![b1, b2],
    }]);
    let add_bytes = add.encode();
    let decoded_edit = ManifestEdit::decode(&add_bytes).unwrap();
    assert_eq!(decoded_edit, add);

    let undo = add.apply_undoable(&mut m).unwrap();
    assert_eq!(m.blobs.len(), 2);
    assert_eq!(undo.files_before(), Vec::new());
    assert_eq!(
        undo.files_after(&m),
        vec![(FileKind::Blob, b1.file), (FileKind::Blob, b2.file)]
    );

    let encoded = m.encode(SALT).expect("valid blobs manifest");
    let decoded = ManifestV2::decode_checked(&manifest_name(m.n), &encoded).unwrap();
    assert_eq!(decoded, m);
    let blob_files: Vec<FileId> = m
        .files()
        .filter(|(k, _)| *k == FileKind::Blob)
        .map(|(_, f)| f.id)
        .collect();
    assert_eq!(blob_files, vec![FileId(30), FileId(31)]);

    // RemoveBlobs removes b1 and records it in files_before, leaving b2.
    let rem = ManifestEdit::new(vec![EditOp::RemoveBlobs {
        ids: vec![FileId(30)],
    }]);
    let rem_bytes = rem.encode();
    let decoded_rem = ManifestEdit::decode(&rem_bytes).unwrap();
    assert_eq!(decoded_rem, rem);

    let rem_undo = rem.apply_undoable(&mut m).unwrap();
    assert_eq!(m.blobs.len(), 1);
    assert!(m.blobs.contains_key(&FileId(31)));
    assert_eq!(rem_undo.files_before(), vec![(FileKind::Blob, b1.file)]);
    assert_eq!(rem_undo.files_after(&m), Vec::new());

    // Undo restores b1.
    rem_undo.restore(&mut m);
    assert_eq!(m.blobs.len(), 2);
    undo.restore(&mut m);
    assert!(m.blobs.is_empty());
}

#[test]
fn legacy_prefix_and_garbage_magic_boundaries() {
    let name = manifest_name(1);
    // Random non-magic bytes whose byte 7 is below format 10 must be treated as torn/Invalid
    // (allowing fallback to an older manifest), never as `UnsupportedFormat` (`ADR-0053`).
    let garbage = b"JUNK000\x05trailing-bytes";
    assert!(matches!(
        ManifestV2::decode_outcome(&name, garbage),
        ManifestDecode::Invalid(_)
    ));

    // Legacy `NXMAN\0\0` prefix with format byte == 10 (never valid for NXMAN) must be Invalid,
    // not `UnsupportedFormat { found: 10, expected: 10 }`.
    let mut bad_nx = Vec::from(LEGACY_NX_MANIFEST_PREFIX);
    bad_nx.push(MANIFEST_V10_MAGIC[7]);
    bad_nx.extend_from_slice(&[0u8; 16]);
    assert!(matches!(
        ManifestV2::decode_outcome(&name, &bad_nx),
        ManifestDecode::Invalid(_)
    ));
}
