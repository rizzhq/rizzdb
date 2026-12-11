//! Fast push-gate compaction tombstone GC and base-level boundary tests.
//!
//! Ensures `CompactionPlan::at_base` and compaction tombstone collection cannot regress under
//! `[profile.ci]`: tombstones hiding older runs at deeper levels or older L0 runs must be
//! preserved (no resurrection), tombstones at their base level below horizon must be dropped,
//! live puts must never be dropped as tombstones, and `keep_tombstones` must retain tombstones
//! while an index is building (`ADR-0030`).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use rizzdb_core::{TableId, Timestamp};
use rizzdb_log::files::FileId;
use rizzdb_log::{SimVfs, Vfs};
use rizzdb_lsm::run::encode_owner_value;
use rizzdb_lsm::{
    Compaction, CompactionConfig, CompactionKind, CompactionOutput, CompactionPlan, LEVELS,
    LevelEdit, Levels, Origin, Picker, RunCursor, RunHandle, RunOptions, RunValue, RunWriter, Seek,
    Tree, TreeActivity, point_read_value,
};

const TABLE: TableId = TableId::new(11);

fn k(n: u32) -> Vec<u8> {
    format!("k{n:04}").into_bytes()
}

fn write_key_run(
    vfs: &dyn Vfs,
    id: u64,
    entries: &[(Vec<u8>, u64, Option<u64>)],
) -> Arc<RunHandle> {
    let mut w = RunWriter::new(
        vfs,
        FileId(id),
        Tree::Keys,
        TABLE,
        1,
        RunOptions {
            block_bytes: 256,
            origin: Origin::Compaction,
            ..RunOptions::default()
        },
    )
    .unwrap();
    for (key, ts, owner) in entries {
        let val = owner.map(encode_owner_value);
        w.push(
            key,
            Timestamp::new(*ts),
            val.as_ref().map(<[u8; 8]>::as_slice),
        )
        .unwrap();
    }
    let run_ref = w.finish().unwrap();
    Arc::new(RunHandle::open(vfs, &run_ref, Tree::Keys, TABLE).unwrap())
}

fn apply_edit(levels: &Levels, edit: &LevelEdit, added: Vec<Arc<RunHandle>>) -> Levels {
    let mut vecs: Vec<Vec<Arc<RunHandle>>> =
        (0..LEVELS).map(|l| levels.level(l).to_vec()).collect();
    for &(l, id) in &edit.removed {
        vecs[l].retain(|r| r.id() != id);
    }
    if edit.level == 0 {
        // Level 0 is newest-first; prepend newly installed runs.
        for run in added.into_iter().rev() {
            vecs[0].insert(0, run);
        }
    } else {
        vecs[edit.level].extend(added);
    }
    Levels::new(Tree::Keys, TABLE, vecs).unwrap()
}

fn add_run(levels: &Levels, level: usize, run: Arc<RunHandle>) -> Levels {
    let edit = LevelEdit {
        removed: Vec::new(),
        level,
        added: vec![run.run().clone()],
        deep: levels.deep_fingerprint(),
    };
    apply_edit(levels, &edit, vec![run])
}

fn run_compaction_to_completion(
    vfs: &dyn Vfs,
    levels: &Levels,
    plan: CompactionPlan,
    config: &CompactionConfig,
    next_id: &mut u64,
) -> (Levels, CompactionOutput, Vec<Arc<RunHandle>>) {
    let mut compaction = Compaction::new(plan, config);
    while !compaction.is_done() {
        compaction
            .step(vfs, &mut || {
                let id = FileId(*next_id);
                *next_id += 1;
                Ok(id)
            })
            .unwrap();
    }
    let out = compaction.finish();
    let added_handles: Vec<Arc<RunHandle>> = out
        .edit
        .added
        .iter()
        .map(|r| Arc::new(RunHandle::open(vfs, r, Tree::Keys, TABLE).unwrap()))
        .collect();
    let updated = apply_edit(levels, &out.edit, added_handles.clone());
    (updated, out, added_handles)
}

fn collect_entries(run: &Arc<RunHandle>) -> Vec<(Vec<u8>, u64, Option<u64>)> {
    let mut c = RunCursor::seek(run.clone(), Seek::First).unwrap();
    let mut out = Vec::new();
    while let Some(e) = c.entry() {
        let v = e.value().map(|rv| match rv {
            RunValue::Owner(o) => *o,
            RunValue::Row(_) => panic!("expected owner entry in key tree"),
        });
        out.push((e.key.to_vec(), e.ts.get(), v));
        c.advance().unwrap();
    }
    out
}

#[test]
fn non_base_tombstone_is_preserved_and_does_not_resurrect_older_key() {
    let vfs = SimVfs::new(1);
    let mut next_id = 10u64;

    // L3 holds an older run spanning [k(10), k(20)] with live values at ts=1.
    let l3 = write_key_run(
        &vfs,
        1,
        &[
            (k(10), 1, Some(100)),
            (k(15), 1, Some(150)),
            (k(20), 1, Some(200)),
        ],
    );
    // L2 holds an overlapping live key so L1 -> L2 is a real Merge (not a TrivialMove).
    let l2 = write_key_run(&vfs, 2, &[(k(25), 2, Some(250))]);
    // L1 holds tombstones below min_key (k(5)), at min_key (k(10)), interior (k(15)),
    // at max_key (k(20)), above max_key (k(30)), plus a newer live put at k(25).
    let l1 = write_key_run(
        &vfs,
        3,
        &[
            (k(5), 4, None),
            (k(10), 4, None),
            (k(15), 4, None),
            (k(20), 4, None),
            (k(25), 5, Some(255)),
            (k(30), 4, None),
        ],
    );

    let levels = Levels::empty(Tree::Keys, TABLE);
    let levels = add_run(&levels, 3, l3);
    let levels = add_run(&levels, 2, l2);
    let levels = add_run(&levels, 1, l1);

    let config = CompactionConfig {
        l0_trigger: 100,
        level_base_bytes: 1,
        level_ratio: 1_000_000,
        ..CompactionConfig::default()
    };

    let plan = Picker::new()
        .pick(&levels, Timestamp::new(10), &config)
        .expect("L1 merge plan");
    assert_eq!(
        (plan.kind, plan.level, plan.output_level),
        (CompactionKind::Merge, 1, 2)
    );
    // Exact range boundary checks on `at_base`: min_key <= key <= max_key.
    assert!(plan.at_base(&k(5)), "below L3 min_key is at base");
    assert!(!plan.at_base(&k(10)), "at L3 min_key is NOT at base");
    assert!(!plan.at_base(&k(15)), "inside L3 range is NOT at base");
    assert!(!plan.at_base(&k(20)), "at L3 max_key is NOT at base");
    assert!(plan.at_base(&k(25)), "above L3 max_key is at base");
    assert!(plan.at_base(&k(30)), "above L3 max_key is at base");

    let (levels, out, added) =
        run_compaction_to_completion(&vfs, &levels, plan, &config, &mut next_id);

    // Only the two base-level tombstones (k(5), k(30)) may be dropped; the three tombstones
    // shadowing L3 (k(10), k(15), k(20)) and the live put k(25) must survive.
    assert_eq!(out.stats.tombstones_dropped, 2);
    assert_eq!(added.len(), 1);
    assert_eq!(added[0].props().tombstones, 3);
    assert_eq!(
        collect_entries(&added[0]),
        vec![
            (k(10), 4, None),
            (k(15), 4, None),
            (k(20), 4, None),
            (k(25), 5, Some(255)),
        ]
    );

    // Verify reads across the full Levels see deletes (no resurrection of L3 keys).
    for deleted in [10, 15, 20] {
        let got = point_read_value(&[], &levels, &k(deleted), Timestamp::new(10)).unwrap();
        assert_eq!(
            got,
            Some(None),
            "key k({deleted}) must stay deleted by tombstone and not resurrect from L3"
        );
    }
    let got25 = point_read_value(&[], &levels, &k(25), Timestamp::new(10)).unwrap();
    assert_eq!(got25, Some(Some(RunValue::Owner(255))));
}

#[test]
fn base_level_tombstone_is_dropped_and_keep_tombstones_retains_it() {
    let vfs = SimVfs::new(2);
    let mut next_id = 20u64;

    // Single L1 run with no deeper runs and max_ts <= horizon: two below-horizon tombstones
    // and one live put at base level.
    let l1 = write_key_run(
        &vfs,
        1,
        &[(k(1), 3, None), (k(2), 4, None), (k(4), 5, Some(44))],
    );
    let levels = add_run(&Levels::empty(Tree::Keys, TABLE), 1, l1);
    let config = CompactionConfig {
        l0_trigger: 100,
        level_base_bytes: 1 << 30,
        ..CompactionConfig::default()
    };

    // Normal GC at horizon=10 drops k(1) and k(2) and retains live put k(4).
    let plan = Picker::new()
        .pick(&levels, Timestamp::new(10), &config)
        .expect("base-level GC plan");
    assert_eq!(plan.kind, CompactionKind::Gc);
    assert!(plan.at_base(&k(1)));
    let (_after_gc, out, added) =
        run_compaction_to_completion(&vfs, &levels, plan, &config, &mut next_id);
    assert_eq!(out.stats.tombstones_dropped, 2);
    assert_eq!(added.len(), 1);
    assert_eq!(added[0].props().tombstones, 0);
    assert_eq!(collect_entries(&added[0]), vec![(k(4), 5, Some(44))]);

    // Score-based merge at base level retains tombstones strictly above horizon (ts=12 > 10)
    // while dropping below-horizon tombstones (ts=3 <= 10).
    let l2_overlap = write_key_run(&vfs, 3, &[(k(4), 2, Some(40))]);
    let l1_above = write_key_run(
        &vfs,
        4,
        &[(k(1), 3, None), (k(3), 12, None), (k(4), 5, Some(44))],
    );
    let merge_levels = add_run(
        &add_run(&Levels::empty(Tree::Keys, TABLE), 2, l2_overlap),
        1,
        l1_above,
    );
    let merge_cfg = CompactionConfig {
        l0_trigger: 100,
        level_base_bytes: 1,
        level_ratio: 1_000_000,
        ..CompactionConfig::default()
    };
    let merge_plan = Picker::new()
        .pick(&merge_levels, Timestamp::new(10), &merge_cfg)
        .expect("base-level merge plan");
    assert_eq!(merge_plan.kind, CompactionKind::Merge);
    let (_after_m, m_out, m_added) =
        run_compaction_to_completion(&vfs, &merge_levels, merge_plan, &merge_cfg, &mut next_id);
    assert_eq!(m_out.stats.tombstones_dropped, 1);
    assert_eq!(m_added[0].props().tombstones, 1);
    assert_eq!(
        collect_entries(&m_added[0]),
        vec![(k(3), 12, None), (k(4), 5, Some(44))]
    );

    // With `building = true` (ADR-0030): shadowed versions are collected, but tombstones are
    // retained because `keep_tombstones` forces `at_base` to return false.
    let l1_shadowed = write_key_run(
        &vfs,
        2,
        &[(k(1), 5, None), (k(1), 4, Some(10)), (k(4), 5, Some(44))],
    );
    let building_levels = add_run(&Levels::empty(Tree::Keys, TABLE), 1, l1_shadowed);
    let building_plan = Picker::new()
        .pick_rules(
            &building_levels,
            Timestamp::new(10),
            &config,
            TreeActivity::IDLE,
            true,
        )
        .expect("building GC plan");
    assert!(building_plan.keep_tombstones);
    assert!(!building_plan.at_base(&k(1)));
    let (_after_b, b_out, b_added) =
        run_compaction_to_completion(&vfs, &building_levels, building_plan, &config, &mut next_id);
    assert_eq!(b_out.stats.tombstones_dropped, 0);
    assert_eq!(b_added[0].props().tombstones, 1);
    assert_eq!(
        collect_entries(&b_added[0]),
        vec![(k(1), 5, None), (k(4), 5, Some(44))]
    );
}

#[test]
fn older_l0_run_prevents_tombstone_drop_in_intra_l0_compaction() {
    let vfs = SimVfs::new(3);
    let mut next_id = 30u64;

    // Large L1 fence forces IntraL0 rather than L0 -> L1 merge.
    let l1_entries: Vec<(Vec<u8>, u64, Option<u64>)> = (100..400u32)
        .map(|i| (k(i), 1, Some(u64::from(i))))
        .collect();
    let l1 = write_key_run(&vfs, 1, &l1_entries);

    // Oldest L0 run (much larger so it stays outside the tiered group of the 2 newer runs)
    // holds live keys in [k(10), k(20)].
    let mut older_l0_entries: Vec<(Vec<u8>, u64, Option<u64>)> =
        vec![(k(10), 1, Some(10)), (k(20), 1, Some(20))];
    for i in 500..700u32 {
        older_l0_entries.push((k(i), 1, Some(u64::from(i))));
    }
    let older_l0 = write_key_run(&vfs, 2, &older_l0_entries);

    // Two newer small L0 runs that form an IntraL0 group; one tombstones k(10) (in older_l0)
    // and k(5) (not in any older run), and touches L1's hull so O > 0.
    let newer_a = write_key_run(
        &vfs,
        3,
        &[(k(5), 4, None), (k(10), 4, None), (k(150), 4, Some(1))],
    );
    let newer_b = write_key_run(&vfs, 4, &[(k(20), 5, None), (k(151), 5, Some(2))]);

    let levels = Levels::empty(Tree::Keys, TABLE);
    let levels = add_run(&levels, 1, l1);
    let levels = add_run(&levels, 0, older_l0);
    let levels = add_run(&levels, 0, newer_a);
    let levels = add_run(&levels, 0, newer_b);

    let config = CompactionConfig {
        l0_trigger: 2,
        l0_stop: 12,
        l0_overlap_ratio: 1,
        level_base_bytes: 1 << 30,
        ..CompactionConfig::default()
    };

    let plan = Picker::new()
        .pick(&levels, Timestamp::new(10), &config)
        .expect("IntraL0 plan");
    assert_eq!(plan.kind, CompactionKind::IntraL0);
    assert!(plan.at_base(&k(5)), "k(5) not in older_l0 or L1");
    assert!(!plan.at_base(&k(10)), "k(10) in older_l0");
    assert!(!plan.at_base(&k(20)), "k(20) in older_l0");

    let (levels, out, added) =
        run_compaction_to_completion(&vfs, &levels, plan, &config, &mut next_id);
    assert_eq!(out.stats.tombstones_dropped, 1);
    assert_eq!(added.len(), 1);
    assert_eq!(added[0].props().tombstones, 2);

    // Older L0 keys k(10) and k(20) remain deleted.
    assert_eq!(
        point_read_value(&[], &levels, &k(10), Timestamp::new(10)).unwrap(),
        Some(None)
    );
    assert_eq!(
        point_read_value(&[], &levels, &k(20), Timestamp::new(10)).unwrap(),
        Some(None)
    );
}
