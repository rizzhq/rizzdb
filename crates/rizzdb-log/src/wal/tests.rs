use super::reader::*;
use super::segment::*;
use super::writer::*;
use super::*;
use crate::codec::{
    CATALOG_KIND_VERSION_11, FORMAT_VERSION, KIND_CATALOG, KIND_VERSION, accumulate_chunks_crc,
    decode_record, encode_record, encode_txn_chunk, encode_txn_commit,
};
use crate::record::{CatalogRecord, Record};
use crate::sync::{AtomicU64, Ordering};
use crate::vfs::{SyncHandle, Vfs, VfsFile, VfsReadFile};
use rizzdb_core::{Error, Result, Timestamp};
use std::sync::Arc;
use std::time::Duration;

#[cfg(test)]
mod unit_tests {
    use super::*;

    /// The valid frame at `pos`: CRC-valid, of payload format [`FORMAT_VERSION`] and decoded,
    /// with its total length and `synced_through`.
    fn frame_at(
        data: &[u8],
        pos: usize,
        header: &SegmentHeader,
    ) -> Option<(Record, usize, Timestamp)> {
        let (payload, len, synced) = checked_frame(data, pos, header)?;
        if payload_format_error("s", payload).is_some() {
            return None;
        }
        decode_record(payload).ok().map(|r| (r, len, synced))
    }

    /// `e` is `UnsupportedFormat` of `kind` naming `file`, with format byte `found`.
    fn unsupported(e: &Error, file: &str, kind: rizzdb_core::FormatKind, found: u8) -> bool {
        let exp = match kind {
            rizzdb_core::FormatKind::WalSegment => u32::from(SEGMENT_FORMAT),
            rizzdb_core::FormatKind::RecordPayload => u32::from(FORMAT_VERSION),
            rizzdb_core::FormatKind::Manifest => u32::from(crate::manifest::MANIFEST_V10_MAGIC[7]),
        };
        matches!(e, Error::UnsupportedFormat(u)
            if u.file == file && u.kind == kind && u.found == u32::from(found) && u.expected == exp)
    }

    /// The sync histogram's quantiles are within one sub-bucket (about 6 %) of the true value
    /// at every scale, and `since` subtracts an earlier snapshot.
    #[test]
    fn sync_stats_quantiles_and_deltas() {
        let mut s = SyncStats::default();
        assert_eq!(s.quantile(0.5), Duration::ZERO);
        for ns in [3u64, 15, 16, 17, 999, 50_000, 1_234_567, 9_000_000_000] {
            let mut one = SyncStats::default();
            one.record(Duration::from_nanos(ns));
            let q = one.quantile(0.5).as_nanos() as f64;
            assert!((q - ns as f64).abs() <= ns as f64 * 0.07 + 1.0, "{ns}: {q}");
        }
        for us in 1..=100 {
            s.record(Duration::from_micros(us));
        }
        let before = s.clone();
        let p50 = s.quantile(0.5).as_nanos() as f64;
        assert!((p50 - 50_000.0).abs() < 50_000.0 * 0.07, "{p50}");
        assert_eq!(s.mean(), Duration::from_nanos(50_500));
        s.record(Duration::from_millis(7));
        let delta = s.since(&before);
        assert_eq!(delta.count, 1);
        assert_eq!(delta.total, Duration::from_millis(7));
        assert!(delta.quantile(0.5) > Duration::from_micros(6_500));
    }
    use crate::record::{CommitRecord, MutationOp, RowMutation};
    use crate::sim::SimVfs;
    use rizzdb_core::{CatalogVersion, Row, RowId, TableId, TxnId, Value};

    /// `appended_bytes` counts every encoded frame (rollovers included), not segment headers.
    #[test]
    fn appended_bytes_count_encoded_frames() {
        let vfs = SimVfs::new(3);
        let shared: Arc<dyn Vfs> = Arc::new(vfs.clone());
        let mut w = WalWriter::create(shared, Timestamp::new(1), 300).unwrap();
        let counter = w.appended_counter();
        let mut expected = 0;
        for ts in 1..=6 {
            let r = rec(ts, 100);
            expected += (FRAME_HEADER + encode_record(&r).len()) as u64;
            w.append(&r).unwrap();
        }
        assert!(list_segments(&vfs).unwrap().len() > 1, "rolled over");
        assert_eq!(w.appended_bytes(), expected);
        assert_eq!(counter.load(std::sync::atomic::Ordering::Relaxed), expected);
    }

    fn rec(ts: u64, size: usize) -> Record {
        Record::Commit(CommitRecord {
            commit_ts: Timestamp::new(ts),
            txn_id: TxnId::new(ts),
            catalog_version: CatalogVersion::new(1),
            mutations: vec![RowMutation {
                table: TableId::ZERO,
                row_id: RowId::new(ts),
                op: MutationOp::Put(Row::new(vec![Value::text(&"x".repeat(size))])),
            }],
        })
    }

    fn setup(segment_size: u64, n: u64) -> (SimVfs, WalWriter) {
        let vfs = SimVfs::new(1);
        let mut w =
            WalWriter::create(Arc::new(vfs.clone()), Timestamp::new(1), segment_size).unwrap();
        for ts in 1..=n {
            w.append(&rec(ts, 100)).unwrap();
        }
        (vfs, w)
    }

    fn timestamps(scan: &WalScan) -> Vec<u64> {
        scan.entries
            .iter()
            .map(|e| e.record.commit_ts().get())
            .collect()
    }

    /// The frame offsets of a segment's valid frames, in order.
    fn frame_offsets(data: &[u8]) -> Vec<usize> {
        let h = SegmentHeader::parse(data).unwrap();
        let mut pos = HEADER_LEN;
        let mut out = Vec::new();
        while let Some((_, len, _)) = frame_at(data, pos, &h) {
            out.push(pos);
            pos += len;
        }
        out
    }

    /// Unsynced appends carry the synced-through timestamp (ADR-0023 decision 2);
    /// a sync point syncs from another handle and raises it; `append` still syncs each frame.
    #[test]
    fn unsynced_appends_and_sync_points() {
        let vfs = SimVfs::new(2);
        let mut w = WalWriter::create(Arc::new(vfs.clone()), Timestamp::new(1), 1 << 20).unwrap();
        assert_eq!(
            (w.appended_through(), w.synced_through()),
            (Timestamp::ZERO, Timestamp::ZERO)
        );
        for ts in 1..=3 {
            w.append_unsynced(&rec(ts, 10)).unwrap();
        }
        assert_eq!(w.appended_through(), Timestamp::new(3));
        assert_eq!(w.synced_through(), Timestamp::ZERO);
        let (name, _) = last_segment(&vfs);
        assert_eq!(
            vfs.durable_content(&name).unwrap().len(),
            HEADER_LEN,
            "nothing synced"
        );
        let point = w.sync_point().unwrap();
        #[allow(clippy::disallowed_methods)] // ADR-0011: a real thread syncs the shared handle
        let synced = std::thread::scope(|s| s.spawn(|| point.sync()).join().unwrap());
        assert_eq!(synced, Ok(Timestamp::new(3)));
        assert_eq!(w.synced_through(), Timestamp::new(3));
        w.append_unsynced(&rec(4, 10)).unwrap();
        w.append(&rec(5, 10)).unwrap();
        assert_eq!(w.synced_through(), Timestamp::new(5));
        let data = vfs.durable_content(&name).unwrap();
        let h = SegmentHeader::parse(&data).unwrap();
        let synced: Vec<u64> = frame_offsets(&data)
            .into_iter()
            .map(|pos| frame_at(&data, pos, &h).unwrap().2.get())
            .collect();
        assert_eq!(synced, vec![0, 0, 0, 3, 3], "synced_through per frame");
        assert_eq!(w.sync_stats().count, 2);
        // An old point already covered skips its sync.
        assert_eq!(point.sync(), Ok(Timestamp::new(3)));
        assert_eq!(w.sync_stats().count, 2);
    }

    /// A rollover syncs the old segment before creating the new one, and raises the
    /// synced-through timestamp to the old segment's last frame.
    #[test]
    fn rollover_syncs_the_old_segment_first() {
        let vfs = SimVfs::new(4);
        let mut w = WalWriter::create(Arc::new(vfs.clone()), Timestamp::new(1), 400).unwrap();
        let mut ts = 1;
        while list_segments(&vfs).unwrap().len() < 2 {
            w.append_unsynced(&rec(ts, 100)).unwrap();
            ts += 1;
        }
        let segments = list_segments(&vfs).unwrap();
        let first = vfs.durable_content(&segments[0].1).unwrap();
        assert_eq!(
            frame_offsets(&first).len() as u64,
            ts - 2,
            "every old frame durable"
        );
        assert_eq!(w.synced_through(), Timestamp::new(ts - 2));
        assert!(w.last_write().rollover);
        for seed in 0..10 {
            assert_eq!(
                vfs.crash(seed)
                    .open(&segments[0].1)
                    .unwrap()
                    .read_all()
                    .unwrap(),
                first
            );
        }
    }

    /// Writes records 1..=n into one segment, syncing only through `synced` (the rest are an
    /// unsynced group), and returns the file system and the segment's name.
    fn group(n: u64, synced: u64) -> (SimVfs, String) {
        let vfs = SimVfs::new(9);
        let mut w = WalWriter::create(Arc::new(vfs.clone()), Timestamp::new(1), 1 << 20).unwrap();
        for ts in 1..=n {
            w.append_unsynced(&rec(ts, 600)).unwrap();
            if ts == synced {
                w.sync_point().unwrap().sync().unwrap();
            }
        }
        let name = list_segments(&vfs).unwrap()[0].1.clone();
        (vfs, name)
    }

    /// Damages frame `i` (0-based) of `name`'s current content, as a torn sector would.
    fn tear(vfs: &SimVfs, name: &str, i: usize) {
        let mut data = vfs.open(name).unwrap().read_all().unwrap();
        let at = frame_offsets(&data)[i] + 30;
        data[at] ^= 0xff;
        vfs.overwrite(name, data);
    }

    /// ADR-0023 decision 5: frame N + 1 torn and N + 2 valid in the last segment is a torn
    /// group (a prefix ending at N, one frame lost after the tear) when N + 2 was appended
    /// before any sync covering N + 1.
    #[test]
    fn torn_group_in_the_last_segment_is_a_prefix() {
        let (vfs, name) = group(3, 1);
        tear(&vfs, &name, 1);
        let scan = read_wal(&vfs, Timestamp::ZERO).unwrap();
        assert_eq!(
            (timestamps(&scan), scan.torn_tail, scan.lost_after_tear),
            (vec![1], true, 1)
        );
        // Two frames after the tear.
        let (vfs, name) = group(4, 1);
        tear(&vfs, &name, 1);
        let scan = read_wal(&vfs, Timestamp::ZERO).unwrap();
        assert_eq!((timestamps(&scan), scan.lost_after_tear), (vec![1], 2));
        // A plain torn tail loses nothing after it.
        let (vfs, name) = group(3, 1);
        tear(&vfs, &name, 2);
        let scan = read_wal(&vfs, Timestamp::ZERO).unwrap();
        assert_eq!((timestamps(&scan), scan.lost_after_tear), (vec![1, 2], 0));
    }

    /// A tear followed by a frame appended after a sync covering the torn frame is
    /// corruption (bit rot in a frame known durable), as is a valid frame repeating the torn
    /// timestamp.
    #[test]
    fn tear_of_a_synced_frame_is_corruption() {
        let (vfs, name) = group(3, 2);
        tear(&vfs, &name, 1);
        assert!(matches!(
            read_wal(&vfs, Timestamp::ZERO),
            Err(Error::WalCorrupted(_))
        ));
        // Two surviving post-tear frames with duplicate or regressing timestamps are corruption.
        let (vfs, name) = group(2, 1);
        let mut data = vfs.open(&name).unwrap().read_all().unwrap();
        let h = SegmentHeader::parse(&data).unwrap();
        let second = frame_offsets(&data)[1];
        data.truncate(second);
        data.extend_from_slice(&[0xab; 40]);
        data.extend_from_slice(&h.frame(&encode_record(&rec(2, 10)), Timestamp::new(1)));
        data.extend_from_slice(&h.frame(&encode_record(&rec(2, 10)), Timestamp::new(1)));
        vfs.overwrite(&name, data);
        assert!(matches!(
            read_wal(&vfs, Timestamp::ZERO),
            Err(Error::WalCorrupted(_))
        ));
    }

    /// The residual window (ADR-0023 amendment): the final
    /// group of the last segment, synced with no later frame appended, has no frame whose
    /// `synced_through` covers it. Bit rot in its first frame then reads as a torn group: a
    /// prefix without the synced frames, reported as `lost_after_tear` (here the whole group;
    /// the caller sees them lost). After `seal` (a clean close) the same damage is corruption.
    #[test]
    fn bit_rot_in_the_final_synced_group_is_reported_and_seal_closes_the_window() {
        let damage = |vfs: &SimVfs, name: &str| {
            let mut data = vfs.durable_content(name).unwrap();
            let at = frame_offsets(&data)[0] + FRAME_HEADER + 5;
            data[at] ^= 0x01;
            vfs.overwrite(name, data);
        };
        let vfs = SimVfs::new(13);
        let mut w = WalWriter::create(Arc::new(vfs.clone()), Timestamp::new(1), 1 << 20).unwrap();
        for ts in 1..=3 {
            w.append_unsynced(&rec(ts, 10)).unwrap();
        }
        assert_eq!(w.sync_point().unwrap().sync(), Ok(Timestamp::new(3)));
        let name = list_segments(&vfs).unwrap()[0].1.clone();
        damage(&vfs, &name);
        let scan = read_wal(&vfs, Timestamp::ZERO).unwrap();
        assert_eq!(
            (scan.entries.len(), scan.torn_tail, scan.lost_after_tear),
            (0, true, 2),
            "the residual window: reported, not detected as corruption"
        );
        // The same group, then a clean close: the segment is no longer the last one.
        let vfs = SimVfs::new(13);
        let mut w = WalWriter::create(Arc::new(vfs.clone()), Timestamp::new(1), 1 << 20).unwrap();
        for ts in 1..=3 {
            w.append_unsynced(&rec(ts, 10)).unwrap();
        }
        w.seal().unwrap();
        assert_eq!(w.synced_through(), Timestamp::new(3));
        assert_eq!(list_segments(&vfs).unwrap().len(), 2);
        w.seal().unwrap();
        assert_eq!(
            list_segments(&vfs).unwrap().len(),
            2,
            "an empty segment stays"
        );
        let name = list_segments(&vfs).unwrap()[0].1.clone();
        damage(&vfs, &name);
        assert!(matches!(
            read_wal(&vfs, Timestamp::ZERO),
            Err(Error::WalCorrupted(_))
        ));
    }

    /// A handle that counts overlapping `sync_data` calls and fails the first one.
    struct Overlap {
        active: AtomicU64,
        max: AtomicU64,
        calls: AtomicU64,
    }

    impl SyncHandle for Overlap {
        fn sync_data(&self) -> Result<()> {
            let now = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.max.fetch_max(now, Ordering::SeqCst);
            #[allow(clippy::disallowed_methods)] // ADR-0011: real threads race on the handle
            std::thread::sleep(Duration::from_millis(2));
            self.active.fetch_sub(1, Ordering::SeqCst);
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                Err(Error::io("sync_data", String::new(), "EIO".to_owned()))
            } else {
                Ok(())
            }
        }
    }

    /// Syncs of one WAL never overlap (a concurrent
    /// `fdatasync` could succeed after another consumed the error), and once one failed no
    /// later sync raises `durable`.
    #[test]
    fn syncs_are_serialized_and_a_failure_is_final() {
        let shared = Arc::new(WalShared::default());
        let file = Arc::new(Overlap {
            active: AtomicU64::new(0),
            max: AtomicU64::new(0),
            calls: AtomicU64::new(0),
        });
        let point = |t| SyncPoint {
            through: Timestamp::new(t),
            file: file.clone(),
            shared: shared.clone(),
        };
        let results: Vec<Result<Timestamp>> = {
            #[allow(clippy::disallowed_methods)] // ADR-0011: real threads race on the handle
            std::thread::scope(|scope| {
                let handles: Vec<_> = (1..=4)
                    .map(|t| {
                        let p = point(t);
                        scope.spawn(move || p.sync())
                    })
                    .collect();
                handles.into_iter().map(|h| h.join().unwrap()).collect()
            })
        };
        assert_eq!(
            file.max.load(Ordering::SeqCst),
            1,
            "no overlapping sync_data"
        );
        assert!(results.iter().all(Result::is_err), "{results:?}");
        assert!(shared.failed());
        assert_eq!(shared.durable.load(Ordering::SeqCst), 0);
    }

    /// Preallocated segments are full-size zero-filled files from creation;
    /// frames overwrite the zeros; the zero tail reads as the end of the log in the last and in
    /// earlier segments; a torn group inside the zeros is still a torn group; unsynced frames
    /// may tear across a crash, synced ones survive.
    #[test]
    fn preallocated_segments_read_their_zero_tail_as_the_end() {
        let vfs = SimVfs::new(17);
        let size = 800;
        let mut w =
            WalWriter::create_with(Arc::new(vfs.clone()), Timestamp::new(1), size, true).unwrap();
        let first = list_segments(&vfs).unwrap()[0].1.clone();
        assert_eq!(
            vfs.durable_content(&first).unwrap().len(),
            size as usize,
            "synced zeros"
        );
        for ts in 1..=12 {
            w.append(&rec(ts, 100)).unwrap();
        }
        let segments = list_segments(&vfs).unwrap();
        assert!(segments.len() > 2, "rolled over: {segments:?}");
        for (_, n) in &segments {
            assert_eq!(vfs.durable_content(n).unwrap().len(), size as usize, "{n}");
        }
        let scan = read_wal(&vfs, Timestamp::ZERO).unwrap();
        assert_eq!(timestamps(&scan), (1..=12).collect::<Vec<_>>());
        assert!(!scan.torn_tail, "a zero tail is a clean end");
        // Unsynced frames in the zeros: a crash keeps a prefix (possibly a torn group).
        for ts in 13..=15 {
            w.append_unsynced(&rec(ts, 100)).unwrap();
        }
        let mut lengths = std::collections::BTreeSet::new();
        for seed in 0..30 {
            let crashed = vfs.crash(seed);
            let scan = read_wal(&crashed, Timestamp::ZERO).unwrap();
            let got = timestamps(&scan);
            assert_eq!(
                got,
                (1..=got.len() as u64).collect::<Vec<_>>(),
                "seed {seed}"
            );
            assert!(got.len() >= 12, "synced frames survive: seed {seed}");
            lengths.insert(got.len());
        }
        assert!(
            lengths.len() > 1,
            "unsynced frames may be lost: {lengths:?}"
        );
        // Torn group in a preallocated last segment.
        let last = list_segments(&vfs).unwrap().last().unwrap().1.clone();
        let mut data = Vfs::open(&vfs, &last).unwrap().read_all().unwrap();
        let offsets = frame_offsets(&data);
        let torn = offsets[offsets.len() - 2];
        data[torn + 30] ^= 0xff;
        vfs.overwrite(&last, data);
        let scan = read_wal(&vfs, Timestamp::ZERO).unwrap();
        assert_eq!((scan.torn_tail, scan.lost_after_tear), (true, 1));
        assert_eq!(timestamps(&scan).last(), Some(&13));
    }

    /// A spare preallocated segment made outside the writer becomes the next
    /// segment at rollover (renamed, header written); spares are never read as log data, and a
    /// new writer removes leftovers. A halt at any operation of a rollover from a spare,
    /// followed by a crash, leaves a WAL that reads as a dense prefix.
    #[test]
    fn spare_segments_become_the_next_segment() {
        let size = 800;
        let vfs = SimVfs::new(23);
        let mut w =
            WalWriter::create_with(Arc::new(vfs.clone()), Timestamp::new(1), size, true).unwrap();
        let maker = w.spare_maker().unwrap();
        assert!(maker.needed());
        assert!(maker.make().unwrap());
        assert!(
            !maker.needed() && !maker.make().unwrap(),
            "one spare at a time"
        );
        let spare = vfs
            .list()
            .unwrap()
            .into_iter()
            .find(|n| n.starts_with(SPARE_PREFIX))
            .unwrap();
        assert_eq!(vfs.durable_content(&spare).unwrap(), vec![0; size as usize]);
        assert_eq!(
            list_segments(&vfs).unwrap().len(),
            1,
            "a spare is no segment"
        );
        let mut ts = 1;
        while list_segments(&vfs).unwrap().len() < 2 {
            w.append(&rec(ts, 100)).unwrap();
            ts += 1;
        }
        assert_eq!(w.spares_used(), 1);
        assert!(
            !vfs.list()
                .unwrap()
                .iter()
                .any(|n| n.starts_with(SPARE_PREFIX))
        );
        assert!(maker.needed());
        let scan = read_wal(&vfs, Timestamp::ZERO).unwrap();
        assert_eq!(timestamps(&scan), (1..ts).collect::<Vec<_>>());
        // A leftover spare is removed by the next writer.
        assert!(maker.make().unwrap());
        drop(w);
        let w =
            WalWriter::create_with(Arc::new(vfs.clone()), Timestamp::new(ts), size, true).unwrap();
        assert!(
            !vfs.list()
                .unwrap()
                .iter()
                .any(|n| n.starts_with(SPARE_PREFIX))
        );
        drop(w);
        // Crash at every operation of appends that roll over onto a spare.
        let run = |halt: Option<u64>| {
            let vfs = SimVfs::new(29);
            let mut w =
                WalWriter::create_with(Arc::new(vfs.clone()), Timestamp::new(1), size, true)
                    .unwrap();
            for ts in 1..=3 {
                w.append(&rec(ts, 100)).unwrap();
            }
            w.spare_maker().unwrap().make().unwrap();
            let start = vfs.ops();
            if let Some(k) = halt {
                vfs.halt_after(k);
            }
            for ts in 4..=12 {
                if w.append(&rec(ts, 100)).is_err() {
                    break;
                }
            }
            (vfs.clone(), vfs.ops() - start)
        };
        let (_, total) = run(None);
        for k in 0..=total {
            let (vfs, _) = run(Some(k));
            for seed in 0..4 {
                let crashed = vfs.crash(seed);
                let scan = read_wal(&crashed, Timestamp::ZERO)
                    .unwrap_or_else(|e| panic!("halt {k}, seed {seed}: {e:?}"));
                let got = timestamps(&scan);
                assert_eq!(got, (1..=got.len() as u64).collect::<Vec<_>>());
                assert!(got.len() >= 3, "synced frames survive");
            }
        }
    }

    /// Adaptive preallocation (`segment_size > 1 MiB`) starts at `1 MiB` active + `1 MiB` spare,
    /// ramps monotonically (`1 → 1 → 2 → 4 → 8 → 8 MiB`) across rollovers even if a stale spare
    /// arrives late, keeps every active segment's `current_segment_size` equal to its file size,
    /// and recovers every committed record cleanly across mixed-size segments and crash halts.
    #[test]
    fn adaptive_preallocation_ramps_up_and_recovers() {
        let mib = ADAPTIVE_MIN_SEGMENT_SIZE;
        let max_seg = 4 * mib;
        let vfs = SimVfs::new(41);
        let mut w = WalWriter::create_with(Arc::new(vfs.clone()), Timestamp::new(1), max_seg, true)
            .unwrap();
        let maker = w.spare_maker().unwrap();

        // Fresh DB: 1 MiB active + 1 MiB spare = 2 MiB total (not 2 * max_seg).
        assert_eq!(w.current_segment_size, mib);
        assert_eq!(
            vfs.durable_content(&segment_name(Timestamp::new(1)))
                .unwrap()
                .len() as u64,
            mib
        );
        assert!(maker.make().unwrap());
        let spare_names: Vec<String> = vfs
            .list()
            .unwrap()
            .into_iter()
            .filter(|n| is_spare_name(n))
            .collect();
        assert_eq!(spare_names.len(), 1);
        assert_eq!(
            vfs.durable_content(&spare_names[0]).unwrap().len() as u64,
            mib
        );

        // Append large payloads (~600 KiB each) so every 2nd append triggers a rollover:
        //   seg 1: 1 MiB (initial)
        //   rollover 1 -> seg 2: 1 MiB (from initial spare), next_segment_size -> 2 MiB
        //   rollover 2 -> seg 3: 2 MiB (from spare), next_segment_size -> 4 MiB
        //   rollover 3 -> seg 4: 4 MiB (from spare), next_segment_size -> 4 MiB (capped)
        let payload_len = 600 * 1024;
        let mut ts = 1u64;
        let mut observed_sizes = vec![w.current_segment_size];
        while observed_sizes.len() < 4 {
            w.append(&rec(ts, payload_len)).unwrap();
            if w.last_write().rollover {
                observed_sizes.push(w.current_segment_size);
                // Verify file on disk matches `current_segment_size`.
                let seg_bytes = vfs
                    .durable_content(&segment_name(Timestamp::new(ts)))
                    .unwrap();
                assert_eq!(seg_bytes.len() as u64, w.current_segment_size);
                assert!(maker.make().unwrap());
            }
            ts += 1;
        }
        assert_eq!(observed_sizes, vec![mib, mib, 2 * mib, 4 * mib]);
        assert_eq!(w.spares_used(), 3);

        // Stale-spare monotonicity check: even if a late `1 MiB` spare lands in the slot after
        // `next_segment_size` already reached `4 MiB`, consuming it sets `current_segment_size`
        // to `1 MiB` (matching the file!) without regressing `next_segment_size` below `4 MiB`.
        {
            let mut slot = w.shared.spare.lock().unwrap();
            if let Some(old) = slot.take() {
                drop(old.file);
                let _ = vfs.remove(&old.name);
            }
            let stale_name = format!("{SPARE_PREFIX}99999999999999999999.spare");
            let mut f = vfs.create_preallocated(&stale_name, mib).unwrap();
            f.sync().unwrap();
            vfs.sync_dir().unwrap();
            *slot = Some(Spare {
                file: f,
                name: stale_name,
                size: mib,
            });
        }
        // Fill the 4 MiB segment until rollover consumes the stale 1 MiB spare.
        loop {
            w.append(&rec(ts, payload_len)).unwrap();
            ts += 1;
            if w.last_write().rollover {
                break;
            }
        }
        assert_eq!(w.current_segment_size, mib);
        assert_eq!(w.shared.next_segment_size.load(Ordering::Acquire), 4 * mib);

        // Recovery reads every single committed record across all heterogeneous segment sizes.
        let scan = read_wal(&vfs, Timestamp::ZERO).unwrap();
        assert_eq!(timestamps(&scan), (1..ts).collect::<Vec<_>>());
    }

    /// Code review of 8b33d43, findings 1 and 3: a failing spare creation leaves no file and
    /// backs off (a bounded number of attempts, then none); a spare whose rename fails is
    /// dropped and the rollover creates its segment inline without failing the WAL.
    #[test]
    fn failed_spares_leave_no_files_and_back_off() {
        let size = 800;
        let vfs = SimVfs::new(37);
        let mut w =
            WalWriter::create_with(Arc::new(vfs.clone()), Timestamp::new(1), size, true).unwrap();
        let maker = w.spare_maker().unwrap();
        let spares = |vfs: &SimVfs| {
            vfs.list()
                .unwrap()
                .into_iter()
                .filter(|n| n.starts_with(SPARE_PREFIX))
                .count()
        };
        vfs.fail_syncs(1.0);
        let before = vfs.appended_bytes(SPARE_PREFIX);
        for _ in 0..10_000 {
            let _ = maker.make();
        }
        let attempts = (vfs.appended_bytes(SPARE_PREFIX) - before) / size;
        assert_eq!(attempts, MAX_SPARE_FAILURES, "bounded attempts, then none");
        assert_eq!(spares(&vfs), 0, "no leftover spare");
        vfs.clear_faults();
        assert!(!maker.make().unwrap(), "stopped after the failures");
        // The rollovers create their segments inline.
        let mut ts = 1;
        while list_segments(&vfs).unwrap().len() < 3 {
            w.append(&rec(ts, 100)).unwrap();
            ts += 1;
        }
        assert_eq!(w.spares_used(), 0);
        // A spare whose rename fails (removed behind the writer's back) is dropped.
        let vfs = SimVfs::new(41);
        let mut w =
            WalWriter::create_with(Arc::new(vfs.clone()), Timestamp::new(1), size, true).unwrap();
        assert!(w.spare_maker().unwrap().make().unwrap());
        let name = vfs
            .list()
            .unwrap()
            .into_iter()
            .find(|n| n.starts_with(SPARE_PREFIX))
            .unwrap();
        vfs.remove(&name).unwrap();
        let mut ts = 1;
        while list_segments(&vfs).unwrap().len() < 2 {
            w.append(&rec(ts, 100)).unwrap();
            ts += 1;
        }
        assert!(!w.poisoned());
        assert_eq!(w.spares_used(), 0);
        assert_eq!(
            timestamps(&read_wal(&vfs, Timestamp::ZERO).unwrap()),
            (1..ts).collect::<Vec<_>>()
        );
    }

    /// The torn-group pattern in a segment that is not the last one is corruption.
    #[test]
    fn torn_group_in_an_earlier_segment_is_corruption() {
        let (vfs, name) = group(3, 1);
        tear(&vfs, &name, 1);
        let mut w = WalWriter::create(Arc::new(vfs.clone()), Timestamp::new(4), 1 << 20).unwrap();
        w.append(&rec(4, 10)).unwrap();
        assert!(matches!(
            read_wal(&vfs, Timestamp::ZERO),
            Err(Error::WalCorrupted(_))
        ));
    }

    /// After a failed sync no later sync raises the synced-through timestamp, through any
    /// sync point, even when the device would now succeed.
    #[test]
    fn no_durable_rise_after_a_sync_failure() {
        let vfs = SimVfs::new(3);
        let mut w = WalWriter::create(Arc::new(vfs.clone()), Timestamp::new(1), 1 << 20).unwrap();
        w.append(&rec(1, 10)).unwrap();
        w.append_unsynced(&rec(2, 10)).unwrap();
        let earlier = w.sync_point().unwrap();
        w.append_unsynced(&rec(3, 10)).unwrap();
        let point = w.sync_point().unwrap();
        vfs.fail_syncs(1.0);
        assert_eq!(point.sync(), Err(Error::CommitOutcomeUnknown));
        vfs.clear_faults();
        assert_eq!(point.sync(), Err(Error::CommitOutcomeUnknown));
        assert_eq!(earlier.sync(), Err(Error::CommitOutcomeUnknown));
        assert_eq!(w.append_unsynced(&rec(4, 10)), Err(Error::Poisoned));
        assert!(w.poisoned());
        assert_eq!(w.synced_through(), Timestamp::new(1));
    }

    /// A segment of another format (P0 1, older 2–6, newer 8 and 255, plus legacy `NXWAL` 1–6;
    /// the header CRC recomputed) that must be read is `UnsupportedFormat`, whatever follows its
    /// header, as the first segment or after a current one; covered by the replay start it is
    /// skipped unread.
    #[test]
    fn segments_of_another_format_are_refused() {
        let first = segment_name(Timestamp::new(1));
        for (legacy_nx, found) in [
            (false, 1u8),
            (false, 2),
            (false, 3),
            (false, 4),
            (false, 5),
            (false, 6),
            (false, 7),
            (false, 8),
            (false, 10),
            (false, 255),
            (true, 1),
            (true, 2),
            (true, 6),
        ] {
            let patch = |vfs: &SimVfs, name: &str, header_only: bool| {
                let mut data = vfs.durable_content(name).unwrap();
                if header_only {
                    data.truncate(HEADER_LEN);
                }
                if legacy_nx {
                    crate::testing::patch_segment_legacy_nx(&mut data, found);
                } else {
                    crate::testing::patch_segment_format(&mut data, found);
                }
                vfs.overwrite(name, data);
            };
            for header_only in [false, true] {
                let vfs = SimVfs::new(1);
                crate::testing::write_segment(&vfs, &[rec(1, 10), rec(2, 10)], 0, None).unwrap();
                patch(&vfs, &first, header_only);
                let e = read_wal(&vfs, Timestamp::ZERO).unwrap_err();
                assert!(
                    unsupported(&e, &first, rizzdb_core::FormatKind::WalSegment, found),
                    "legacy={legacy_nx} {found} {header_only}: {e:?}"
                );
                // Covered by the replay start, it is skipped unread.
                let mut w =
                    WalWriter::create(Arc::new(vfs.clone()), Timestamp::new(3), 1 << 20).unwrap();
                w.append(&rec(3, 10)).unwrap();
                assert_eq!(
                    timestamps(&read_wal(&vfs, Timestamp::new(2)).unwrap()),
                    vec![3]
                );
            }
            // After a current segment.
            let vfs = SimVfs::new(2);
            crate::testing::write_segment(&vfs, &[rec(1, 10)], 0, None).unwrap();
            let (second, _) = crate::testing::write_segment(&vfs, &[rec(2, 10)], 0, None).unwrap();
            patch(&vfs, &second, false);
            let e = read_wal(&vfs, Timestamp::ZERO).unwrap_err();
            assert!(
                unsupported(&e, &second, rizzdb_core::FormatKind::WalSegment, found),
                "legacy={legacy_nx} {found}: {e:?}"
            );
        }
    }

    /// A segment of a newer
    /// binary (a valid header CRC, format byte 10) and a CRC-valid frame of payload format 9 are
    /// `UnsupportedFormat`; a newer segment holds data, whatever follows; a torn last segment
    /// whose format byte is high but whose header CRC is invalid keeps the torn-header handling.
    #[test]
    fn newer_formats_are_refused_and_torn_headers_stay_torn() {
        let first = segment_name(Timestamp::new(1));
        let mut newer = SegmentHeader::new(Timestamp::new(1), 9).encode();
        crate::testing::patch_segment_format(&mut newer, SEGMENT_FORMAT + 1);
        for tail in [vec![0u8; 40], vec![1u8; 40]] {
            let vfs = SimVfs::new(1);
            let mut bytes = newer.clone();
            bytes.extend_from_slice(&tail);
            let mut f = vfs.create(&first).unwrap();
            f.append(&bytes).unwrap();
            f.sync().unwrap();
            let e = read_wal(&vfs, Timestamp::ZERO).unwrap_err();
            assert!(
                unsupported(
                    &e,
                    &first,
                    rizzdb_core::FormatKind::WalSegment,
                    SEGMENT_FORMAT + 1
                ),
                "{e:?}"
            );
            // Review of items 2–3: a directory holding it holds data (no create deletes it).
            assert!(crate::checkpoint::holds_data(&vfs, &vfs.list().unwrap()).unwrap());
        }
        let mut zeros = newer.clone();
        zeros.extend_from_slice(&[0; 40]);
        assert!(segment_holds_data(&newer) && segment_holds_data(&zeros));
        // A high format byte under an invalid header CRC, then zeros: a torn last segment.
        let vfs = SimVfs::new(2);
        crate::testing::write_segment(&vfs, &[rec(1, 10)], 0, None).unwrap();
        let mut torn = SegmentHeader::new(Timestamp::new(2), 9).encode();
        crate::testing::patch_segment_format(&mut torn, SEGMENT_FORMAT + 1);
        torn[24] ^= 1;
        torn.extend_from_slice(&[0; 40]);
        let mut f = vfs.create(&segment_name(Timestamp::new(2))).unwrap();
        f.append(&torn).unwrap();
        f.sync().unwrap();
        assert!(!segment_holds_data(&torn), "a torn header holds no data");
        assert_eq!(
            timestamps(&read_wal(&vfs, Timestamp::ZERO).unwrap()),
            vec![1]
        );
        // Payload format 9 in a valid current segment frame: refused.
        let vfs = SimVfs::new(3);
        let header = SegmentHeader::new(Timestamp::new(1), 5);
        let mut payload = encode_record(&rec(1, 10));
        payload[0] = FORMAT_VERSION + 1;
        let mut bytes = header.encode();
        bytes.extend_from_slice(&header.frame(&payload, Timestamp::ZERO));
        let mut f = vfs.create(&first).unwrap();
        f.append(&bytes).unwrap();
        f.sync().unwrap();
        let e = read_wal(&vfs, Timestamp::ZERO).unwrap_err();
        assert!(
            unsupported(
                &e,
                &first,
                rizzdb_core::FormatKind::RecordPayload,
                FORMAT_VERSION + 1
            ),
            "{e:?}"
        );
    }

    /// A CRC-valid frame that does not decode is corruption, never a tear, even as the last
    /// frame: a catalog record with change tag 1 or 7 (a removed column projection's create or
    /// drop) in payload format 6; a CRC-valid frame of another payload format (0–5, 255) is
    /// `UnsupportedFormat`.
    #[test]
    fn crc_valid_frames_that_do_not_decode_are_corruption() {
        let header = SegmentHeader::new(Timestamp::new(1), 5);
        let first = segment_name(Timestamp::new(1));
        let catalog = |tag: u8| {
            let mut p = vec![FORMAT_VERSION, KIND_CATALOG, KIND_VERSION];
            p.extend_from_slice(&2u64.to_le_bytes());
            p.extend_from_slice(&1u64.to_le_bytes());
            p.push(tag);
            p.extend_from_slice(&0u32.to_le_bytes());
            p
        };
        let segment = |payload: &[u8]| {
            let vfs = SimVfs::new(4);
            let mut bytes = header.encode();
            bytes.extend_from_slice(&header.frame(&encode_record(&rec(1, 10)), Timestamp::ZERO));
            bytes.extend_from_slice(&header.frame(payload, Timestamp::ZERO));
            let mut f = vfs.create(&first).unwrap();
            f.append(&bytes).unwrap();
            f.sync().unwrap();
            vfs
        };
        for (payload, reason) in [
            (catalog(1), "invalid catalog change tag 1"),
            (catalog(7), "invalid catalog change tag 7"),
        ] {
            match read_wal(&segment(&payload), Timestamp::ZERO) {
                Err(Error::WalCorrupted(c)) => {
                    assert!(c.reason.contains(reason), "{}", c.reason);
                }
                other => panic!("{reason}: expected WalCorrupted, got {other:?}"),
            }
        }
        for found in [0u8, 1, 2, 3, 4, 5, 255] {
            let mut payload = encode_record(&rec(2, 10));
            payload[0] = found;
            let e = read_wal(&segment(&payload), Timestamp::ZERO).unwrap_err();
            assert!(
                unsupported(&e, &first, rizzdb_core::FormatKind::RecordPayload, found),
                "{found}: {e:?}"
            );
        }
    }

    #[test]
    fn segment_names() {
        assert_eq!(
            segment_name(Timestamp::new(7)),
            "wal-00000000000000000007.log"
        );
        assert_eq!(
            parse_segment_name("wal-00000000000000000007.log"),
            Some(Timestamp::new(7))
        );
        assert_eq!(parse_segment_name("wal-7.log"), None);
    }

    /// The segment iterator yields one segment at a time (covered ones skipped unread) whose
    /// entries concatenate to `read_wal`'s; the loss scan counts the frames of the segments not
    /// yet returned.
    #[test]
    fn segment_iterator_and_frame_count() {
        let (vfs, _) = setup(400, 10);
        let segments = list_segments(&vfs).unwrap();
        let mut reader = WalReader::new(&vfs, Timestamp::new(6)).unwrap();
        let mut seen = Vec::new();
        let mut first = None;
        while let Some(s) = reader.next_segment().unwrap() {
            assert!(!s.torn_tail);
            assert_eq!(segment_name(s.first_commit_ts), s.name);
            first.get_or_insert(s.first_commit_ts);
            seen.extend(s.entries.iter().map(|e| e.record.commit_ts().get()));
        }
        assert_eq!(seen, (7..=10).collect::<Vec<_>>());
        assert!(first.unwrap() > segments[0].0, "covered segments skipped");
        let mut reader = WalReader::new(&vfs, Timestamp::ZERO).unwrap();
        let s = reader.next_segment().unwrap().unwrap();
        let rest = reader.count_remaining_frames().unwrap();
        assert_eq!(
            rest,
            (10 - s.entries.len() as u64, Some(Timestamp::new(10)))
        );
        assert_eq!(
            reader.next_segment().unwrap(),
            None,
            "nothing after the scan"
        );
    }

    #[test]
    fn round_trip_with_rollover_and_skip() {
        let (vfs, _) = setup(400, 10);
        let segments = list_segments(&vfs).unwrap();
        assert!(segments.len() > 2, "rolled over: {segments:?}");
        assert_eq!(
            timestamps(&read_wal(&vfs, Timestamp::ZERO).unwrap()),
            (1..=10).collect::<Vec<_>>()
        );
        assert_eq!(
            timestamps(&read_wal(&vfs, Timestamp::new(6)).unwrap()),
            (7..=10).collect::<Vec<_>>()
        );
        // Every rollover synced the directory: all segments are durable.
        assert!(
            segments
                .iter()
                .all(|(_, n)| vfs.durable_content(n).is_some())
        );
    }

    #[test]
    fn covered_segments_are_not_read() {
        let (vfs, _) = setup(400, 10);
        let segments = list_segments(&vfs).unwrap();
        vfs.overwrite(&segments[0].1, b"garbage".to_vec());
        let after = Timestamp::new(segments[1].0.get() - 1);
        read_wal(&vfs, after).unwrap();
        assert!(read_wal(&vfs, Timestamp::ZERO).is_err());
    }

    #[test]
    fn oversized_frame_goes_alone_into_an_empty_segment() {
        let vfs = SimVfs::new(1);
        let mut w = WalWriter::create(Arc::new(vfs.clone()), Timestamp::new(1), 256).unwrap();
        w.append(&rec(1, 1000)).unwrap();
        w.append(&rec(2, 1000)).unwrap();
        assert_eq!(list_segments(&vfs).unwrap().len(), 2);
        assert_eq!(
            timestamps(&read_wal(&vfs, Timestamp::ZERO).unwrap()),
            vec![1, 2]
        );
    }

    #[test]
    fn too_large_is_rejected_without_poisoning() {
        let (vfs, mut w) = setup(1 << 20, 1);
        assert!(matches!(
            w.append(&rec(2, MAX_RECORD)),
            Err(Error::TransactionTooLarge { .. })
        ));
        assert!(!w.poisoned());
        w.append(&rec(2, 10)).unwrap();
        assert_eq!(
            timestamps(&read_wal(&vfs, Timestamp::ZERO).unwrap()),
            vec![1, 2]
        );
    }

    #[test]
    fn io_failure_poisons() {
        let (vfs, mut w) = setup(1 << 20, 1);
        vfs.fail_syncs(1.0);
        assert_eq!(w.append(&rec(2, 10)), Err(Error::CommitOutcomeUnknown));
        vfs.fail_syncs(0.0);
        // The failure is permanent (ADR-0023 decision 2.3): appends (nothing written:
        // `Poisoned`, code review finding 4) and sync points.
        assert_eq!(w.append(&rec(3, 10)), Err(Error::Poisoned));
        assert_eq!(w.append_unsynced(&rec(3, 10)), Err(Error::Poisoned));
        assert_eq!(w.sync_point().unwrap_err(), Error::CommitOutcomeUnknown);
        assert_eq!(w.synced_through(), Timestamp::new(1));
    }

    fn last_segment(vfs: &SimVfs) -> (String, Vec<u8>) {
        let name = list_segments(vfs).unwrap().last().unwrap().1.clone();
        let data = vfs.durable_content(&name).unwrap();
        (name, data)
    }

    #[test]
    fn torn_tails_are_detected() {
        for cut in [1, 5, 20, 60] {
            let (vfs, _) = setup(1 << 20, 3);
            let (name, data) = last_segment(&vfs);
            vfs.overwrite(&name, data[..data.len() - cut].to_vec());
            let scan = read_wal(&vfs, Timestamp::ZERO).unwrap();
            assert_eq!(
                (timestamps(&scan), scan.torn_tail),
                (vec![1, 2], true),
                "cut {cut}"
            );
        }
        let (vfs, _) = setup(1 << 20, 3);
        let (name, mut data) = last_segment(&vfs);
        data.extend_from_slice(&[0; 700]);
        vfs.overwrite(&name, data);
        let scan = read_wal(&vfs, Timestamp::ZERO).unwrap();
        // A zero tail is the end of the log (preallocated segments), not a tear.
        assert_eq!(
            (timestamps(&scan), scan.torn_tail),
            (vec![1, 2, 3], false),
            "zero tail"
        );
    }

    #[test]
    fn corruption_before_a_valid_frame_is_an_error() {
        let (vfs, _) = setup(1 << 20, 3);
        let (name, mut data) = last_segment(&vfs);
        data[HEADER_LEN + 20] ^= 0xff; // inside record 1, records 2 and 3 follow
        vfs.overwrite(&name, data);
        assert!(matches!(
            read_wal(&vfs, Timestamp::ZERO),
            Err(Error::WalCorrupted(_))
        ));
    }

    #[test]
    fn corruption_in_a_non_last_segment_is_an_error() {
        let (vfs, _) = setup(400, 10);
        let segments = list_segments(&vfs).unwrap();
        let name = &segments[segments.len() - 2].1;
        let mut data = vfs.durable_content(name).unwrap();
        let n = data.len();
        data[n - 3] ^= 0xff;
        vfs.overwrite(name, data);
        assert!(matches!(
            read_wal(&vfs, Timestamp::ZERO),
            Err(Error::WalCorrupted(_))
        ));
    }

    #[test]
    fn missing_middle_segment_is_an_error() {
        let (vfs, _) = setup(400, 10);
        let segments = list_segments(&vfs).unwrap();
        vfs.remove(&segments[1].1).unwrap();
        assert!(matches!(
            read_wal(&vfs, Timestamp::ZERO),
            Err(Error::WalCorrupted(_))
        ));
    }

    #[test]
    fn header_must_match_name() {
        let (vfs, _) = setup(1 << 20, 2);
        let (name, mut data) = last_segment(&vfs);
        data[8] = 9;
        vfs.overwrite(&name, data);
        assert!(matches!(
            read_wal(&vfs, Timestamp::ZERO),
            Err(Error::WalCorrupted(_))
        ));
    }

    #[test]
    fn torn_header_of_last_segment_is_a_torn_tail() {
        let (vfs, _) = setup(1 << 20, 1);
        let mut f = vfs.create(&segment_name(Timestamp::new(2))).unwrap();
        f.append(&SEGMENT_MAGIC[..5]).unwrap();
        let scan = read_wal(&vfs, Timestamp::ZERO).unwrap();
        assert_eq!((timestamps(&scan), scan.torn_tail), (vec![1], true));
    }

    #[test]
    fn torn_last_header_does_not_hide_a_missing_segment() {
        let (vfs, _) = setup(400, 10);
        let segments = list_segments(&vfs).unwrap();
        let n = segments.len();
        vfs.remove(&segments[n - 2].1).unwrap();
        vfs.overwrite(&segments[n - 1].1, SEGMENT_MAGIC[..3].to_vec());
        assert!(matches!(
            read_wal(&vfs, Timestamp::ZERO),
            Err(Error::WalCorrupted(_))
        ));
    }

    #[test]
    fn missing_first_segment_is_an_error() {
        let (vfs, _) = setup(400, 10);
        let segments = list_segments(&vfs).unwrap();
        vfs.remove(&segments[0].1).unwrap();
        assert!(matches!(
            read_wal(&vfs, Timestamp::ZERO),
            Err(Error::WalCorrupted(_))
        ));
    }

    #[test]
    fn records_must_be_dense_within_a_segment() {
        let vfs = SimVfs::new(1);
        let mut w = WalWriter::create(Arc::new(vfs.clone()), Timestamp::new(1), 1 << 20).unwrap();
        w.append(&rec(1, 10)).unwrap();
        w.append(&rec(1, 10)).unwrap(); // duplicate timestamp
        assert!(
            matches!(read_wal(&vfs, Timestamp::ZERO), Err(Error::WalCorrupted(c)) if c.reason.contains("expected"))
        );
        let vfs = SimVfs::new(1);
        let mut w = WalWriter::create(Arc::new(vfs.clone()), Timestamp::new(1), 1 << 20).unwrap();
        w.append(&rec(1, 10)).unwrap();
        w.append(&rec(3, 10)).unwrap(); // gap
        assert!(read_wal(&vfs, Timestamp::ZERO).is_err());
        // Records <= after are still checked for density.
        assert!(read_wal(&vfs, Timestamp::new(5)).is_err());
    }

    #[test]
    fn garbage_then_next_frame_in_last_segment_is_corruption() {
        let (vfs, _) = setup(1 << 20, 2);
        let (name, mut data) = last_segment(&vfs);
        data.extend_from_slice(&[0xab; 37]);
        let header = SegmentHeader::parse(&data).unwrap();
        // `synced_through = 3 >= torn (= 3)` proves frame 3 was durable past the torn gap.
        data.extend_from_slice(&header.frame(&encode_record(&rec(3, 10)), Timestamp::new(3)));
        vfs.overwrite(&name, data);
        assert!(matches!(
            read_wal(&vfs, Timestamp::ZERO),
            Err(Error::WalCorrupted(_))
        ));
    }

    #[test]
    fn invalid_frames() {
        let h = SegmentHeader::new(Timestamp::new(1), 42);
        let payload = encode_record(&rec(1, 10));
        let good = h.frame(&payload, Timestamp::ZERO);
        assert!(frame_at(&good, 0, &h).is_some());
        let mut zero_len = good.clone();
        zero_len[..4].copy_from_slice(&0u32.to_le_bytes());
        assert!(frame_at(&zero_len, 0, &h).is_none());
        let mut huge = good.clone();
        huge[..4].copy_from_slice(&(MAX_RECORD as u32 + 1).to_le_bytes());
        assert!(frame_at(&huge, 0, &h).is_none());
        let undecodable = h.frame(&[9, 9, 9], Timestamp::ZERO); // valid CRC, unknown format version
        assert!(frame_at(&undecodable, 0, &h).is_none());
        assert!(frame_at(&good[..good.len() - 1], 0, &h).is_none());
    }

    #[test]
    fn write_and_rollover_failures_poison() {
        let (vfs, mut w) = setup(1 << 20, 1);
        vfs.fail_writes(1.0);
        assert_eq!(w.append(&rec(2, 10)), Err(Error::CommitOutcomeUnknown));
        vfs.clear_faults();
        assert_eq!(w.append(&rec(2, 10)), Err(Error::Poisoned));

        let (vfs, mut w) = setup(200, 1);
        vfs.halt_after(0); // the rollover's create fails
        assert_eq!(w.append(&rec(2, 100)), Err(Error::CommitOutcomeUnknown));
        assert!(w.poisoned());
    }

    #[test]
    fn segment_zero_is_corruption_not_a_panic() {
        let vfs = SimVfs::new(1);
        let mut f = vfs.create(&segment_name(Timestamp::ZERO)).unwrap();
        f.append(&SegmentHeader::new(Timestamp::ZERO, 1).encode())
            .unwrap();
        f.append(&[1, 2, 3]).unwrap();
        assert!(matches!(
            read_wal(&vfs, Timestamp::ZERO),
            Err(Error::WalCorrupted(_))
        ));
    }

    /// A torn in-flight frame whose payload embeds a frame for the next timestamp, framed with
    /// `inner`'s salt (the outer frame's header sector was lost).
    fn embed_in_torn_tail(vfs: &SimVfs, inner: impl Fn(u64) -> SegmentHeader) {
        let (name, mut data) = last_segment(vfs);
        let header = SegmentHeader::parse(&data).unwrap();
        let inner = inner(header.salt);
        // Find an inner frame for timestamp 2 made only of ASCII bytes, so it fits in a Text.
        let inner = (0u64..)
            .map(|txn| {
                let mut r = rec(2, 1);
                if let Record::Commit(c) = &mut r {
                    c.txn_id = TxnId::new(txn);
                }
                inner.frame(&encode_record(&r), Timestamp::new(2))
            })
            .find(|f| f.iter().all(u8::is_ascii))
            .unwrap();
        let text: String = inner.iter().map(|b| char::from(*b)).collect();
        let mut outer = rec(2, 0);
        if let Record::Commit(c) = &mut outer
            && let MutationOp::Put(row) = &mut c.mutations[0].op
        {
            *row = Row::new(vec![Value::text(&text)]);
        }
        let mut torn = header.frame(&encode_record(&outer), Timestamp::ZERO);
        torn[..8].fill(0);
        data.extend_from_slice(&torn);
        vfs.overwrite(&name, data);
    }

    /// A frame built with
    /// another salt and embedded in user data is not valid in the segment, so the database
    /// recovers.
    #[test]
    fn embedded_frame_in_torn_tail_recovers() {
        let (vfs, _) = setup(1 << 20, 1);
        embed_in_torn_tail(&vfs, |salt| {
            SegmentHeader::new(Timestamp::new(1), salt.wrapping_add(1))
        });
        let scan = read_wal(&vfs, Timestamp::ZERO).unwrap();
        assert_eq!((timestamps(&scan), scan.torn_tail), (vec![1], true));
        // Only a frame with the segment's own salt (unknown to a writer of user data) is valid
        // there; it is still reported as corruption.
        let (vfs, _) = setup(1 << 20, 1);
        embed_in_torn_tail(&vfs, |salt| SegmentHeader::new(Timestamp::new(1), salt));
        assert!(matches!(
            read_wal(&vfs, Timestamp::ZERO),
            Err(Error::WalCorrupted(_))
        ));
    }

    #[test]
    fn segment_header_layout() {
        let h = SegmentHeader::new(Timestamp::new(7), 0x0102_0304_0506_0708);
        let bytes = h.encode();
        let mut expected = b"RZWAL\0\0\x09".to_vec();
        expected.extend_from_slice(&7u64.to_le_bytes());
        expected.extend_from_slice(&0x0102_0304_0506_0708u64.to_le_bytes());
        let crc = crate::crc32c(&expected);
        expected.extend_from_slice(&crc.to_le_bytes());
        assert_eq!(bytes, expected);
        assert_eq!(bytes.len(), HEADER_LEN);
        assert_eq!(SegmentHeader::parse(&bytes), Some(h));
        for cut in 0..bytes.len() {
            assert_eq!(SegmentHeader::parse(&bytes[..cut]), None, "cut {cut}");
        }
        for i in 0..bytes.len() {
            let mut flipped = bytes.clone();
            flipped[i] ^= 0x10;
            assert_eq!(SegmentHeader::parse(&flipped), None, "byte {i}");
        }
        // A header of another format byte parses to nothing, its CRC valid or not
        // (the reader refuses it, `segments_of_another_format_are_refused`).
        for format in [0u8, 1, 2, 7, 8, 10, 255] {
            let mut other = bytes.clone();
            crate::testing::patch_segment_format(&mut other, format);
            assert_eq!(SegmentHeader::parse(&other), None, "format {format}");
        }
    }

    #[test]
    fn frame_crc_mixes_in_the_salt() {
        let payload = encode_record(&rec(1, 10));
        let h = SegmentHeader::new(Timestamp::new(1), 99);
        let framed = h.frame(&payload, Timestamp::new(0x55));
        let len = (payload.len() as u32).to_le_bytes();
        let mut covered = 99u64.to_le_bytes().to_vec();
        covered.extend_from_slice(&len);
        covered.extend_from_slice(&0x55u64.to_le_bytes());
        covered.extend_from_slice(&payload);
        assert_eq!(framed[..4], len);
        assert_eq!(framed[4..8], crate::crc32c(&covered).to_le_bytes());
        assert_eq!(framed[8..16], 0x55u64.to_le_bytes(), "synced_through");
        assert_eq!(framed[16..], payload[..]);
        assert_eq!(
            frame_at(&framed, 0, &h).map(|f| f.2),
            Some(Timestamp::new(0x55))
        );
        // A changed `synced_through` fails the CRC.
        let mut changed = framed.clone();
        changed[8] ^= 1;
        assert!(frame_at(&changed, 0, &h).is_none());
        // The same frame in a segment with another salt is invalid.
        assert!(frame_at(&framed, 0, &h).is_some());
        let other = SegmentHeader::new(Timestamp::new(1), 100);
        assert!(frame_at(&framed, 0, &other).is_none());
    }

    #[test]
    fn frame_copied_into_another_segment_is_invalid() {
        let (vfs, _) = setup(400, 10);
        let segments = list_segments(&vfs).unwrap();
        let first = vfs.durable_content(&segments[0].1).unwrap();
        let (name, mut data) = last_segment(&vfs);
        // The next record, framed for the first segment (with its salt) and appended to the
        // last one: not a valid frame there.
        let header = SegmentHeader::parse(&data).unwrap();
        let ts = read_wal(&vfs, Timestamp::ZERO).unwrap().entries.len() as u64 + 1;
        let copied = SegmentHeader::parse(&first)
            .unwrap()
            .frame(&encode_record(&rec(ts, 100)), Timestamp::ZERO);
        assert!(frame_at(&copied, 0, &header).is_none());
        data.extend_from_slice(&copied);
        vfs.overwrite(&name, data);
        let scan = read_wal(&vfs, Timestamp::ZERO).unwrap();
        assert_eq!(scan.entries.len() as u64, ts - 1);
        assert!(scan.torn_tail, "an invalid frame at the end is a torn tail");
    }

    #[test]
    fn flipped_salt_bit_with_frames_after_it_is_corruption() {
        let (vfs, _) = setup(1 << 20, 3);
        let (name, mut data) = last_segment(&vfs);
        data[20] ^= 0x01; // inside the salt
        vfs.overwrite(&name, data);
        assert!(matches!(
            read_wal(&vfs, Timestamp::ZERO),
            Err(Error::WalCorrupted(c)) if c.offset == 0
        ));
    }

    #[test]
    fn torn_segment_headers() {
        // A header cut anywhere, or zeroed, followed only by zeros: a torn empty segment.
        let header = SegmentHeader::new(Timestamp::new(2), 5).encode();
        for (cut, zeros) in [(0, 0), (5, 0), (20, 0), (27, 0), (20, 700), (0, 28)] {
            let (vfs, _) = setup(1 << 20, 1);
            let mut data = header[..cut].to_vec();
            data.extend(std::iter::repeat_n(0, zeros));
            vfs.create(&segment_name(Timestamp::new(2)))
                .unwrap()
                .append(&data)
                .unwrap();
            let scan = read_wal(&vfs, Timestamp::ZERO).unwrap();
            assert_eq!(
                (timestamps(&scan), scan.torn_tail),
                (vec![1], true),
                "cut {cut} zeros {zeros}"
            );
        }
        // A header with a bad checksum followed by zeros is torn too; followed by a non-zero
        // byte it is corruption.
        for (tail, corrupt) in [(0u8, false), (1, true)] {
            let (vfs, _) = setup(1 << 20, 1);
            let mut data = header.clone();
            data[25] ^= 0xff;
            data.extend_from_slice(&[0, 0, tail, 0]);
            vfs.create(&segment_name(Timestamp::new(2)))
                .unwrap()
                .append(&data)
                .unwrap();
            assert_eq!(read_wal(&vfs, Timestamp::ZERO).is_err(), corrupt);
        }
    }

    #[test]
    fn invalid_header_of_a_non_last_segment_is_corruption() {
        let (vfs, _) = setup(400, 10);
        let segments = list_segments(&vfs).unwrap();
        let name = &segments[segments.len() - 2].1;
        let mut data = vfs.durable_content(name).unwrap();
        data[24] ^= 1; // header_crc
        vfs.overwrite(name, data);
        assert!(matches!(
            read_wal(&vfs, Timestamp::ZERO),
            Err(Error::WalCorrupted(c)) if c.offset == 0
        ));
    }

    #[test]
    fn segment_holds_data_uses_the_header() {
        let (vfs, _) = setup(1 << 20, 2);
        let (_, data) = last_segment(&vfs);
        assert!(segment_holds_data(&data));
        let header = SegmentHeader::parse(&data).unwrap();
        let mut resalted = SegmentHeader::new(header.first_commit_ts, header.salt ^ 4).encode();
        resalted.extend_from_slice(&data[HEADER_LEN..]);
        assert!(!segment_holds_data(&resalted), "frames of another salt");
        assert!(!segment_holds_data(&data[..HEADER_LEN]), "header only");
        assert!(!segment_holds_data(&data[..20]), "torn header");
        let mut zeros = data[..20].to_vec();
        zeros.resize(600, 0);
        assert!(!segment_holds_data(&zeros), "torn header followed by zeros");
    }

    #[test]
    fn invalid_header_with_bytes_after_it_holds_data() {
        let (vfs, _) = setup(1 << 20, 2);
        let (_, data) = last_segment(&vfs);
        for at in [0, 7, 10, 20, 25] {
            let mut bad = data.clone();
            bad[at] ^= 0x10;
            assert!(SegmentHeader::parse(&bad).is_none(), "byte {at}");
            assert!(segment_holds_data(&bad), "byte {at}");
        }
        assert!(
            segment_holds_data(&data[HEADER_LEN - 1..]),
            "misaligned bytes"
        );
        // A torn header with a single non-zero byte after the header area.
        let mut torn = data[..20].to_vec();
        torn.resize(600, 0);
        torn[300] = 1;
        assert!(segment_holds_data(&torn));
    }

    /// A current header whose format byte is 1 (rotted, or a P0 segment) is
    /// `UnsupportedFormat { found: 1 }` (before, `WalCorrupted` at offset 7), with frames or
    /// header only (never a torn tail), and holds data.
    #[test]
    fn format_byte_corrupted_to_1_is_refused() {
        let (vfs, _) = setup(1 << 20, 3);
        let (name, mut data) = last_segment(&vfs);
        data[7] = 1;
        assert!(segment_holds_data(&data));
        assert!(segment_holds_data(&data[..HEADER_LEN]), "header only");
        vfs.overwrite(&name, data.clone());
        let e = read_wal(&vfs, Timestamp::ZERO).unwrap_err();
        assert!(
            unsupported(&e, &name, rizzdb_core::FormatKind::WalSegment, 1),
            "{e:?}"
        );
        vfs.overwrite(&name, data[..HEADER_LEN].to_vec());
        let e = read_wal(&vfs, Timestamp::ZERO).unwrap_err();
        assert!(
            unsupported(&e, &name, rizzdb_core::FormatKind::WalSegment, 1),
            "{e:?}"
        );
        // Shorter than a P0 header: still refused, not torn.
        vfs.overwrite(&name, data[..10].to_vec());
        let e = read_wal(&vfs, Timestamp::ZERO).unwrap_err();
        assert!(
            unsupported(&e, &name, rizzdb_core::FormatKind::WalSegment, 1),
            "{e:?}"
        );
    }

    /// The pre-filter's offsets: `commit_ts` at payload offset 3; every filtered byte (kind,
    /// `kind_version`) matters; the payload format byte is not filtered; a payload
    /// shorter than 11 bytes is filtered.
    #[test]
    fn pre_filter_offsets() {
        let h = SegmentHeader::new(Timestamp::new(1), 3);
        let framed = h.frame(&encode_record(&rec(5, 1)), Timestamp::ZERO);
        let ts_at = FRAME_HEADER + 3;
        assert_eq!(framed[ts_at..ts_at + 8], 5u64.to_le_bytes());
        assert!(plausible_frame(&framed, 0, Timestamp::new(4)));
        assert!(
            !plausible_frame(&framed, 0, Timestamp::new(5)),
            "not after 5"
        );
        assert!(frame_at(&framed, 0, &h).is_some());
        for (i, value) in [(FRAME_HEADER + 1, 9), (FRAME_HEADER + 2, 9)] {
            let mut bad = framed.clone();
            bad[i] = value;
            assert!(!plausible_frame(&bad, 0, Timestamp::new(4)), "byte {i}");
        }
        for value in [0u8, 1, 4, 5, FORMAT_VERSION + 1, 255] {
            let mut other = framed.clone();
            other[FRAME_HEADER] = value;
            assert!(
                plausible_frame(&other, 0, Timestamp::new(4)),
                "payload {value}"
            );
        }
        assert!(!plausible_frame(
            &framed[..FRAME_HEADER + 10],
            0,
            Timestamp::ZERO
        ));
    }

    /// A `Vfs` whose random source returns scripted values.
    struct ScriptedRandom {
        vfs: SimVfs,
        values: std::sync::Mutex<Vec<u64>>,
    }

    impl Vfs for ScriptedRandom {
        fn create(&self, name: &str) -> Result<Box<dyn VfsFile>> {
            self.vfs.create(name)
        }
        fn open(&self, name: &str) -> Result<Box<dyn VfsFile>> {
            self.vfs.open(name)
        }
        fn list(&self) -> Result<Vec<String>> {
            self.vfs.list()
        }
        fn rename(&self, from: &str, to: &str) -> Result<()> {
            self.vfs.rename(from, to)
        }
        fn remove(&self, name: &str) -> Result<()> {
            self.vfs.remove(name)
        }
        fn sync_dir(&self) -> Result<()> {
            self.vfs.sync_dir()
        }
        fn random_u64(&self) -> u64 {
            self.values.lock().unwrap().remove(0)
        }
        fn lock(&self) -> Result<Box<dyn crate::vfs::VfsLock>> {
            self.vfs.lock()
        }
        fn exists(&self, name: &str) -> Result<bool> {
            self.vfs.exists(name)
        }
        fn export(
            &self,
            name: &str,
            len: u64,
            dest: &dyn crate::vfs::Vfs,
            to: &str,
        ) -> rizzdb_core::Result<u64> {
            self.vfs.export(name, len, dest, to)
        }
    }

    fn salts(vfs: &SimVfs) -> Vec<u64> {
        list_segments(vfs)
            .unwrap()
            .iter()
            .map(|(_, n)| {
                SegmentHeader::parse(&vfs.durable_content(n).unwrap())
                    .unwrap()
                    .salt
            })
            .collect()
    }

    /// Segment salts are deterministic and never repeat the previous segment.
    #[test]
    fn salts_are_deterministic_and_never_repeat_the_previous_segment() {
        let (a, _) = setup(400, 10);
        let (b, _) = setup(400, 10);
        assert_eq!(salts(&a), salts(&b), "same seed, same salts");
        assert!(salts(&a).windows(2).all(|w| w[0] != w[1]));
        assert_ne!(
            salts(&a),
            salts(&{
                let vfs = SimVfs::new(2);
                let mut w =
                    WalWriter::create(Arc::new(vfs.clone()), Timestamp::new(1), 400).unwrap();
                for ts in 1..=10 {
                    w.append(&rec(ts, 100)).unwrap();
                }
                vfs
            })
        );

        // Equal draws are redrawn, on rollover and when a writer starts after an existing
        // segment (as recovery does).
        let sim = SimVfs::new(1);
        let vfs = Arc::new(ScriptedRandom {
            vfs: sim.clone(),
            values: std::sync::Mutex::new(vec![5, 5, 5, 6, 6, 6, 7]),
        });
        let mut w = WalWriter::create(vfs.clone(), Timestamp::new(1), 200).unwrap();
        w.append(&rec(1, 100)).unwrap();
        w.append(&rec(2, 100)).unwrap(); // rollover
        assert_eq!(salts(&sim), vec![5, 6]);
        drop(w);
        WalWriter::create(vfs.clone(), Timestamp::new(3), 200).unwrap();
        assert_eq!(salts(&sim), vec![5, 6, 7]);
        assert!(vfs.values.lock().unwrap().is_empty());
    }

    /// Segments whose format byte is 1 covered by
    /// the replay start are skipped unread; one that must be read is refused, also torn; it
    /// holds data if a byte after its 16-byte header is non-zero.
    #[test]
    fn p0_segments_covered_or_read() {
        let p0 = |vfs: &SimVfs, records: &[Record]| {
            let (name, _) = crate::testing::write_segment(vfs, records, 0, None).unwrap();
            let mut data = vfs.durable_content(&name).unwrap();
            data[7] = 1;
            vfs.overwrite(&name, data);
            name
        };
        let vfs = SimVfs::new(1);
        let first = p0(&vfs, &[rec(1, 10), rec(2, 10)]);
        p0(&vfs, &[rec(3, 10)]);
        let mut w = WalWriter::create(Arc::new(vfs.clone()), Timestamp::new(4), 1 << 20).unwrap();
        w.append(&rec(4, 10)).unwrap();
        w.append(&rec(5, 10)).unwrap();
        let e = read_wal(&vfs, Timestamp::ZERO).unwrap_err();
        assert!(
            unsupported(&e, &first, rizzdb_core::FormatKind::WalSegment, 1),
            "{e:?}"
        );
        assert_eq!(
            timestamps(&read_wal(&vfs, Timestamp::new(3)).unwrap()),
            vec![4, 5]
        );
        // A torn one as the last segment is refused too, and holds data.
        let vfs = SimVfs::new(1);
        let name = p0(&vfs, &[rec(1, 10), rec(2, 10)]);
        let (_, data) = last_segment(&vfs);
        assert!(segment_holds_data(&data));
        vfs.overwrite(&name, data[..data.len() - 3].to_vec());
        let e = read_wal(&vfs, Timestamp::ZERO).unwrap_err();
        assert!(
            unsupported(&e, &name, rizzdb_core::FormatKind::WalSegment, 1),
            "{e:?}"
        );
        // Its first 16 bytes alone hold no data; one non-zero byte after them does.
        assert!(!segment_holds_data(&data[..16]));
        let mut zeros = data[..16].to_vec();
        zeros.resize(100, 0);
        assert!(!segment_holds_data(&zeros));
        zeros[50] = 1;
        assert!(segment_holds_data(&zeros));
    }

    /// `take_skip` takes a skip only while one is left.
    #[test]
    fn take_skip_takes_only_what_is_left() {
        let skip = AtomicU64::new(0);
        assert!(!take_skip(&skip));
        assert_eq!(skip.load(Ordering::Relaxed), 0);
        skip.store(1, Ordering::Relaxed);
        assert!(take_skip(&skip));
        assert_eq!(skip.load(Ordering::Relaxed), 0);
        assert!(!take_skip(&skip));
        assert_eq!(skip.load(Ordering::Relaxed), 0);
    }

    /// After a failed creation `make` skips
    /// `2^k − 1` calls, each through `take_skip`'s one atomic update (not a separate load and
    /// decrement), and then makes the spare.
    #[test]
    fn make_skips_its_backoff_calls_through_take_skip() {
        let size = 800;
        let vfs = SimVfs::new(37);
        let w =
            WalWriter::create_with(Arc::new(vfs.clone()), Timestamp::new(1), size, true).unwrap();
        let maker = w.spare_maker().unwrap();
        let taken = || SKIPS_TAKEN.with(std::cell::Cell::get);
        let attempts = |vfs: &SimVfs| vfs.appended_bytes(SPARE_PREFIX) / size;
        let first = attempts(&vfs);
        vfs.fail_syncs(1.0);
        let before = taken();
        assert!(maker.make().is_err());
        assert!(
            !maker.make().unwrap(),
            "one call skipped after the first failure"
        );
        assert_eq!(taken() - before, 1, "the skip taken by take_skip");
        assert!(maker.make().is_err());
        assert_eq!(attempts(&vfs) - first, 2);
        assert_eq!(maker.failures(), 2);
        vfs.clear_faults();
        let before = taken();
        for call in 0..3 {
            assert!(
                !maker.make().unwrap(),
                "call {call} skipped after the second failure"
            );
        }
        assert_eq!(taken() - before, 3, "each skip taken by take_skip");
        assert_eq!(attempts(&vfs) - first, 2, "no creation while skipping");
        assert!(maker.make().unwrap(), "the spare after the skips");
        assert_eq!(taken() - before, 3);
    }

    /// Two callers that both see one skip left take it once; the counter
    /// never wraps (a wrap to `u64::MAX` stopped preallocation for good).
    #[test]
    fn take_skip_never_underflows_under_two_callers() {
        const START: u64 = 1;
        let skip = Arc::new(AtomicU64::new(START));
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let other = {
            let (skip, barrier) = (Arc::clone(&skip), Arc::clone(&barrier));
            #[allow(clippy::disallowed_methods)] // ADR-0011: real threads race on the counter
            std::thread::spawn(move || {
                let mut taken = 0u64;
                for _ in 0..10_000 {
                    barrier.wait();
                    taken += u64::from(take_skip(&skip));
                    barrier.wait();
                    barrier.wait();
                }
                taken
            })
        };
        let mut taken = 0u64;
        for round in 0..10_000 {
            barrier.wait();
            taken += u64::from(take_skip(&skip));
            barrier.wait();
            let left = skip.load(Ordering::Relaxed);
            assert!(left <= START, "round {round}: {left} skips left");
            skip.store(START, Ordering::Relaxed);
            barrier.wait();
        }
        let taken = taken + other.join().expect("the other caller");
        assert_eq!(taken, 10_000 * START, "one skip taken per round");
    }

    #[test]
    fn segment_list_covered_pins_chunked_segments_until_commit_covered() {
        let segs = SegmentList::new(vec![
            (Timestamp::new(1), segment_name(Timestamp::new(1))),
            (Timestamp::new(7), segment_name(Timestamp::new(7))),
            (Timestamp::new(10), segment_name(Timestamp::new(10))),
        ]);
        // Before any chunked txn, replayed_after = 7 covers segment 1 (successor starts at 7).
        assert_eq!(
            segs.covered(Timestamp::new(7)),
            vec![segment_name(Timestamp::new(1))]
        );

        // An in-flight chunk written to segment 1 pins segment 1 and later segments.
        segs.note_chunk_appended(TxnId::new(42), Timestamp::new(1));
        assert!(segs.covered(Timestamp::new(7)).is_empty());
        assert!(segs.covered(Timestamp::new(10)).is_empty());

        // Committing the chunked txn at ts=7 (in segment 7) pins segment 1 until
        // `replayed_after > 7` (i.e. `replay_from >= 7` so `replayed_after >= 8`).
        segs.note_chunk_committed(TxnId::new(42), Timestamp::new(7));
        assert!(segs.covered(Timestamp::new(7)).is_empty());
        assert_eq!(
            segs.covered(Timestamp::new(8)),
            vec![segment_name(Timestamp::new(1))]
        );

        // Recovery re-seeds pins via `pin_chunk_span`, and aborting an in-flight chunk releases it.
        segs.pin_chunk_span(Timestamp::new(1), Timestamp::new(9));
        assert!(segs.covered(Timestamp::new(9)).is_empty());
        assert_eq!(
            segs.covered(Timestamp::new(10)),
            vec![
                segment_name(Timestamp::new(1)),
                segment_name(Timestamp::new(7)),
            ]
        );

        segs.note_chunk_appended(TxnId::new(99), Timestamp::new(7));
        assert_eq!(
            segs.covered(Timestamp::new(10)),
            vec![segment_name(Timestamp::new(1))]
        );
        segs.note_chunk_aborted(TxnId::new(99));
        assert_eq!(
            segs.covered(Timestamp::new(10)),
            vec![
                segment_name(Timestamp::new(1)),
                segment_name(Timestamp::new(7)),
            ]
        );
    }

    #[test]
    fn segment_list_earliest_required_segment_covers_active_in_flight_and_committed_spans() {
        let segs = SegmentList::new(vec![
            (Timestamp::new(1), segment_name(Timestamp::new(1))),
            (Timestamp::new(5), segment_name(Timestamp::new(5))),
            (Timestamp::new(10), segment_name(Timestamp::new(10))),
        ]);
        assert_eq!(segs.current_segment_first_ts(), Some(Timestamp::new(10)));
        // Active covering segment for replayed_after=13 is segment 10.
        assert_eq!(
            segs.earliest_required_segment(Timestamp::new(13)),
            Some(Timestamp::new(10))
        );
        // Active covering segment for replayed_after=7 is segment 5.
        assert_eq!(
            segs.earliest_required_segment(Timestamp::new(7)),
            Some(Timestamp::new(5))
        );

        // Committed chunk span starting at segment 1 with commit_ts=12 pulls replayed_after=12
        // back to segment 1, while replayed_after=13 ignores it.
        segs.pin_chunk_span(Timestamp::new(1), Timestamp::new(12));
        assert_eq!(
            segs.earliest_required_segment(Timestamp::new(12)),
            Some(Timestamp::new(1))
        );
        assert_eq!(
            segs.earliest_required_segment(Timestamp::new(13)),
            Some(Timestamp::new(10))
        );

        // An in-flight chunk in segment 5 pulls any higher replayed_after back to segment 5.
        segs.note_chunk_appended(TxnId::new(77), Timestamp::new(5));
        assert_eq!(
            segs.earliest_required_segment(Timestamp::new(13)),
            Some(Timestamp::new(5))
        );
        segs.note_chunk_aborted(TxnId::new(77));
        assert_eq!(
            segs.earliest_required_segment(Timestamp::new(13)),
            Some(Timestamp::new(10))
        );
    }

    #[test]
    fn verify_backup_wal_checks_chunk_completeness_and_bounds() {
        let vfs = SimVfs::new(8401);
        let mut w = WalWriter::create(Arc::new(vfs.clone()), Timestamp::new(1), 450).unwrap();
        let mut r = rec(1, 1);
        w.append(&r).unwrap();
        let (crc0, seg0_ts) = w
            .append_chunk(&crate::record::TxnChunkRecord {
                txn_id: TxnId::new(50),
                chunk_no: 0,
                mutations: vec![crate::RowMutation {
                    table: TableId::new(0),
                    row_id: RowId::new(1),
                    op: crate::MutationOp::Put(Row::new(vec![Value::text(&"a".repeat(250))])),
                }],
            })
            .unwrap();
        assert_eq!(seg0_ts, Timestamp::new(1));
        r = rec(2, 2);
        w.append(&r).unwrap();
        let (crc1, seg1_ts) = w
            .append_chunk(&crate::record::TxnChunkRecord {
                txn_id: TxnId::new(50),
                chunk_no: 1,
                mutations: vec![crate::RowMutation {
                    table: TableId::new(0),
                    row_id: RowId::new(2),
                    op: crate::MutationOp::Put(Row::new(vec![Value::text(&"b".repeat(250))])),
                }],
            })
            .unwrap();
        assert!(seg1_ts > seg0_ts);
        let chunks_crc = accumulate_chunks_crc(accumulate_chunks_crc(0, crc0), crc1);
        w.append_txn_commit_unsynced(&crate::record::TxnCommitRecord {
            commit_ts: Timestamp::new(3),
            txn_id: TxnId::new(50),
            catalog_version: CatalogVersion::ZERO,
            chunk_count: 2,
            chunks_crc,
            mutations: Vec::new(),
        })
        .unwrap();
        w.sync_point().unwrap().sync().unwrap();
        drop(w);

        // Complete WAL passes for min_replay_from=2, backup_ts=3 (chunk 0 is in covered seg 1).
        verify_backup_wal(&vfs, Timestamp::new(2), Timestamp::new(3)).unwrap();
        // Mismatched backup_ts (too high or too low) fails with WalCorrupted.
        assert!(matches!(
            verify_backup_wal(&vfs, Timestamp::new(2), Timestamp::new(4)),
            Err(Error::WalCorrupted(_))
        ));
        assert!(matches!(
            verify_backup_wal(&vfs, Timestamp::new(1), Timestamp::new(2)),
            Err(Error::WalCorrupted(_))
        ));

        // Dropping segment 1 (holding chunk 0) fails pre-ack verification.
        let segs = list_segments(&vfs).unwrap();
        assert!(segs.len() >= 2, "chunked txn must span >= 2 WAL segments");
        assert_eq!(segs[0].0, Timestamp::new(1));
        vfs.remove(&segs[0].1).unwrap();
        assert!(matches!(
            verify_backup_wal(&vfs, Timestamp::new(2), Timestamp::new(3)),
            Err(Error::WalCorrupted(_))
        ));
    }

    #[test]
    fn orphan_chunk_advances_max_seen_txn_id_and_frame_ts_skips_chunks() {
        let vfs = SimVfs::new(8111);
        let mut w = WalWriter::create(Arc::new(vfs.clone()), Timestamp::new(1), 1 << 20).unwrap();
        w.append(&rec(1, 10)).unwrap();
        w.append_chunk(&crate::record::TxnChunkRecord {
            txn_id: TxnId::new(42),
            chunk_no: 0,
            mutations: vec![RowMutation {
                table: TableId::new(0),
                row_id: RowId::new(1),
                op: MutationOp::Put(Row::new(vec![Value::Int64(1)])),
            }],
        })
        .unwrap();
        w.append_abort(TxnId::new(55)).unwrap();
        w.append(&rec(2, 10)).unwrap();
        w.sync_point().unwrap().sync().unwrap();
        drop(w);

        let mut reader = WalReader::new(&vfs, Timestamp::ZERO).unwrap();
        let mut seen_ts = Vec::new();
        while let Some(entry) = reader.next_entry().unwrap() {
            seen_ts.push(entry.record.commit_ts().get());
        }
        assert_eq!(seen_ts, vec![1, 2]);
        assert_eq!(reader.max_seen_txn_id(), Some(TxnId::new(55)));

        // Even when `after >= 2` skips all commits, covered/active chunk/abort frames still
        // report `max_seen_txn_id` and `count_remaining_frames` does not misread `txn_id` as a ts.
        let mut reader2 = WalReader::new(&vfs, Timestamp::new(2)).unwrap();
        assert!(reader2.next_entry().unwrap().is_none());
        assert_eq!(reader2.max_seen_txn_id(), Some(TxnId::new(55)));
    }

    #[test]
    fn torn_chunk_preceding_unsynced_txn_commit_recovers_as_torn_tail() {
        let vfs = SimVfs::new(8112);
        let mut w = WalWriter::create(Arc::new(vfs.clone()), Timestamp::new(1), 1 << 20).unwrap();
        w.append(&rec(1, 10)).unwrap();
        w.sync_point().unwrap().sync().unwrap();
        drop(w);

        let (name, mut data) = last_segment(&vfs);
        let h = SegmentHeader::parse(&data).unwrap();
        // Append a torn (corrupted) TxnChunk followed by a valid unsynced TxnCommit at ts=2
        // (synced_through = 1 < 2) in the same unsynced group.
        let mut torn_chunk = h.frame(
            &encode_txn_chunk(&crate::record::TxnChunkRecord {
                txn_id: TxnId::new(7),
                chunk_no: 0,
                mutations: vec![],
            }),
            Timestamp::new(1),
        );
        let last = torn_chunk.len() - 1;
        torn_chunk[last] ^= 0xff;
        data.extend_from_slice(&torn_chunk);
        data.extend_from_slice(&h.frame(
            &encode_txn_commit(&crate::record::TxnCommitRecord {
                commit_ts: Timestamp::new(2),
                txn_id: TxnId::new(7),
                catalog_version: CatalogVersion::ZERO,
                chunk_count: 1,
                chunks_crc: 0,
                mutations: vec![],
            }),
            Timestamp::new(1),
        ));
        vfs.overwrite(&name, data);

        let scan = read_wal(&vfs, Timestamp::ZERO).unwrap();
        assert_eq!(timestamps(&scan), vec![1]);
        assert!(scan.torn_tail);
        assert_eq!(scan.lost_after_tear, 1);

        // Also verify a torn KIND_TXN_CHUNK followed by an unsynced Single(Commit) at ts == torn
        // (concurrent normal commit interleaved with chunked commit before sync).
        let vfs2 = SimVfs::new(8113);
        let mut w2 = WalWriter::create(Arc::new(vfs2.clone()), Timestamp::new(1), 1 << 20).unwrap();
        w2.append(&rec(1, 10)).unwrap();
        w2.sync_point().unwrap().sync().unwrap();
        drop(w2);
        let (name2, mut data2) = last_segment(&vfs2);
        let h2 = SegmentHeader::parse(&data2).unwrap();
        let mut torn_chunk2 = h2.frame(
            &encode_txn_chunk(&crate::record::TxnChunkRecord {
                txn_id: TxnId::new(8),
                chunk_no: 0,
                mutations: vec![RowMutation {
                    table: TableId::new(0),
                    row_id: RowId::new(1),
                    op: MutationOp::Put(Row::new(vec![Value::Int64(1)])),
                }],
            }),
            Timestamp::new(1),
        );
        let last2 = torn_chunk2.len() - 1;
        torn_chunk2[last2] ^= 0xff;
        data2.extend_from_slice(&torn_chunk2);
        data2.extend_from_slice(&h2.frame(&encode_record(&rec(2, 10)), Timestamp::new(1)));
        vfs2.overwrite(&name2, data2);
        let scan2 = read_wal(&vfs2, Timestamp::ZERO).unwrap();
        assert_eq!(timestamps(&scan2), vec![1]);
        assert!(scan2.torn_tail);
        assert_eq!(scan2.lost_after_tear, 1);

        // Sparse-sector crash: zero out the entire header and first 2 payload bytes of the torn
        // `TxnChunk` preceding a valid unsynced `Single(2)`. Recovery must decide solely from
        // CRC-verified post-tear frames (`synced < torn` and advancing `min_ts`), never by peeking
        // at unverified torn bytes.
        let vfs3 = SimVfs::new(8114);
        let mut w3 = WalWriter::create(Arc::new(vfs3.clone()), Timestamp::new(1), 1 << 20).unwrap();
        w3.append(&rec(1, 10)).unwrap();
        w3.sync_point().unwrap().sync().unwrap();
        drop(w3);
        let (name3, mut data3) = last_segment(&vfs3);
        let h3 = SegmentHeader::parse(&data3).unwrap();
        let mut sparse_chunk = h3.frame(
            &encode_txn_chunk(&crate::record::TxnChunkRecord {
                txn_id: TxnId::new(9),
                chunk_no: 0,
                mutations: vec![RowMutation {
                    table: TableId::new(0),
                    row_id: RowId::new(1),
                    op: MutationOp::Put(Row::new(vec![Value::text(&"x".repeat(600))])),
                }],
            }),
            Timestamp::new(1),
        );
        // Zero the first 512 bytes (frame header + payload format/kind header + prefix of body).
        for b in &mut sparse_chunk[..512] {
            *b = 0;
        }
        data3.extend_from_slice(&sparse_chunk);
        data3.extend_from_slice(&h3.frame(&encode_record(&rec(2, 10)), Timestamp::new(1)));
        vfs3.overwrite(&name3, data3);
        let scan3 = read_wal(&vfs3, Timestamp::ZERO).unwrap();
        assert_eq!(timestamps(&scan3), vec![1]);
        assert!(scan3.torn_tail);
        assert_eq!(scan3.lost_after_tear, 1);

        // Regressing timestamps (`ts = 3` then `ts = 2`) among post-tear frames are corruption.
        let vfs4 = SimVfs::new(8115);
        let mut w4 = WalWriter::create(Arc::new(vfs4.clone()), Timestamp::new(1), 1 << 20).unwrap();
        w4.append(&rec(1, 10)).unwrap();
        w4.sync_point().unwrap().sync().unwrap();
        drop(w4);
        let (name4, mut data4) = last_segment(&vfs4);
        let h4 = SegmentHeader::parse(&data4).unwrap();
        data4.extend_from_slice(&sparse_chunk);
        data4.extend_from_slice(&h4.frame(&encode_record(&rec(3, 10)), Timestamp::new(1)));
        data4.extend_from_slice(&h4.frame(&encode_record(&rec(2, 10)), Timestamp::new(1)));
        vfs4.overwrite(&name4, data4);
        assert!(matches!(
            read_wal(&vfs4, Timestamp::ZERO),
            Err(Error::WalCorrupted(_))
        ));

        // A CRC-valid post-tear frame of this segment with `ts == last_ts` (`ts < torn`) must be
        // caught and rejected as `WalCorrupted` rather than skipped by `plausible_frame_head`.
        let vfs5 = SimVfs::new(8117);
        let mut w5 = WalWriter::create(Arc::new(vfs5.clone()), Timestamp::new(1), 1 << 20).unwrap();
        w5.append(&rec(1, 10)).unwrap();
        w5.sync_point().unwrap().sync().unwrap();
        drop(w5);
        let (name5, mut data5) = last_segment(&vfs5);
        let h5 = SegmentHeader::parse(&data5).unwrap();
        data5.extend_from_slice(&sparse_chunk);
        data5.extend_from_slice(&h5.frame(&encode_record(&rec(1, 10)), Timestamp::ZERO));
        vfs5.overwrite(&name5, data5);
        assert!(matches!(
            read_wal(&vfs5, Timestamp::ZERO),
            Err(Error::WalCorrupted(_))
        ));

        // A post-tear `WalFrame::Pair(2, 3)` followed by a duplicate `Single(3)` must be rejected
        // as `WalCorrupted` because `Pair` consumes both timestamps `2` and `3`.
        let vfs6 = SimVfs::new(8118);
        let mut w6 = WalWriter::create(Arc::new(vfs6.clone()), Timestamp::new(1), 1 << 20).unwrap();
        w6.append(&rec(1, 10)).unwrap();
        w6.sync_point().unwrap().sync().unwrap();
        drop(w6);
        let (name6, mut data6) = last_segment(&vfs6);
        let h6 = SegmentHeader::parse(&data6).unwrap();
        let cat = crate::record::CatalogRecord {
            commit_ts: Timestamp::new(2),
            catalog_version: CatalogVersion::new(1),
            change: crate::record::CatalogChange::DropTable {
                table: TableId::new(0),
            },
        };
        let commit = CommitRecord {
            commit_ts: Timestamp::new(3),
            txn_id: TxnId::new(10),
            catalog_version: CatalogVersion::new(1),
            mutations: Vec::new(),
        };
        data6.extend_from_slice(&sparse_chunk);
        data6.extend_from_slice(&h6.frame(
            &crate::codec::encode_catalog_and_commit(&cat, &commit),
            Timestamp::new(1),
        ));
        data6.extend_from_slice(&h6.frame(&encode_record(&rec(3, 10)), Timestamp::new(1)));
        vfs6.overwrite(&name6, data6);
        assert!(matches!(
            read_wal(&vfs6, Timestamp::ZERO),
            Err(Error::WalCorrupted(_))
        ));
    }

    #[test]
    fn pair_chunked_wal_roundtrip_torn_tail_and_crc_checks() {
        let vfs = SimVfs::new(8119);
        let mut w = WalWriter::create(Arc::new(vfs.clone()), Timestamp::new(1), 1 << 20).unwrap();
        w.append(&rec(1, 10)).unwrap();
        w.sync_point().unwrap().sync().unwrap();

        let (crc0, _) = w
            .append_chunk(&crate::record::TxnChunkRecord {
                txn_id: TxnId::new(42),
                chunk_no: 0,
                mutations: vec![RowMutation {
                    table: TableId::new(1),
                    row_id: RowId::new(0),
                    op: MutationOp::Put(Row::new(vec![Value::Int64(100)])),
                }],
            })
            .unwrap();
        let (crc1, _) = w
            .append_chunk(&crate::record::TxnChunkRecord {
                txn_id: TxnId::new(42),
                chunk_no: 1,
                mutations: vec![RowMutation {
                    table: TableId::new(1),
                    row_id: RowId::new(1),
                    op: MutationOp::Put(Row::new(vec![Value::Int64(200)])),
                }],
            })
            .unwrap();
        let mut chunks_crc = 0u32;
        chunks_crc = crate::codec::accumulate_chunks_crc(chunks_crc, crc0);
        chunks_crc = crate::codec::accumulate_chunks_crc(chunks_crc, crc1);

        let cat = crate::record::CatalogRecord {
            commit_ts: Timestamp::new(2),
            catalog_version: CatalogVersion::new(1),
            change: crate::record::CatalogChange::DropTable {
                table: TableId::new(0),
            },
        };
        let tc = crate::record::TxnCommitRecord {
            commit_ts: Timestamp::new(3),
            txn_id: TxnId::new(42),
            catalog_version: CatalogVersion::new(1),
            chunk_count: 2,
            chunks_crc,
            mutations: Vec::new(),
        };
        w.append_pair_chunked(&cat, &tc).unwrap();
        drop(w);

        // 1. Clean read yields Single(1), Catalog(2), Commit(3) with both chunks in order.
        let mut reader = WalReader::new(&vfs, Timestamp::ZERO).unwrap();
        let e1 = reader.next_entry().unwrap().unwrap();
        assert_eq!(e1.record.commit_ts(), Timestamp::new(1));
        assert!(e1.chunks.is_empty());
        let e2 = reader.next_entry().unwrap().unwrap();
        assert_eq!(e2.record, Record::Catalog(cat.clone()));
        assert!(e2.chunks.is_empty());
        let e3 = reader.next_entry().unwrap().unwrap();
        assert_eq!(e3.record.commit_ts(), Timestamp::new(3));
        assert_eq!(e3.chunks.len(), 2);
        let c0 = read_chunk(&vfs, &e3.chunks[0]).unwrap();
        let c1 = read_chunk(&vfs, &e3.chunks[1]).unwrap();
        assert_eq!(c0.chunk_no, 0);
        assert_eq!(c1.chunk_no, 1);
        assert!(reader.next_entry().unwrap().is_none());
        assert_eq!(reader.max_seen_txn_id(), Some(TxnId::new(42)));

        // 2. Covered-segment prescan (`after == 3`) skips cleanly and drops txn 42's chunks.
        let mut reader_covered = WalReader::new(&vfs, Timestamp::new(3)).unwrap();
        assert!(reader_covered.next_entry().unwrap().is_none());

        // 3. Corrupting the `chunks_crc` in a `PairChunked` frame yields `WalCorrupted`.
        let vfs_bad = SimVfs::new(8120);
        let mut w_bad =
            WalWriter::create(Arc::new(vfs_bad.clone()), Timestamp::new(1), 1 << 20).unwrap();
        w_bad.append(&rec(1, 10)).unwrap();
        w_bad.sync_point().unwrap().sync().unwrap();
        w_bad
            .append_chunk(&crate::record::TxnChunkRecord {
                txn_id: TxnId::new(43),
                chunk_no: 0,
                mutations: vec![RowMutation {
                    table: TableId::new(1),
                    row_id: RowId::new(0),
                    op: MutationOp::Put(Row::new(vec![Value::Int64(1)])),
                }],
            })
            .unwrap();
        let bad_tc = crate::record::TxnCommitRecord {
            commit_ts: Timestamp::new(3),
            txn_id: TxnId::new(43),
            catalog_version: CatalogVersion::new(1),
            chunk_count: 1,
            chunks_crc: 0xDEAD_BEEF,
            mutations: Vec::new(),
        };
        w_bad.append_pair_chunked(&cat, &bad_tc).unwrap();
        drop(w_bad);
        assert!(matches!(
            read_wal(&vfs_bad, Timestamp::ZERO),
            Err(Error::WalCorrupted(_))
        ));

        // 4. Torn `PairChunked` after valid `TxnChunk`s recovers strictly to pre-DDL ts=1.
        let vfs_torn = SimVfs::new(8121);
        let mut w_torn =
            WalWriter::create(Arc::new(vfs_torn.clone()), Timestamp::new(1), 1 << 20).unwrap();
        w_torn.append(&rec(1, 10)).unwrap();
        w_torn.sync_point().unwrap().sync().unwrap();
        let (tcrc, _) = w_torn
            .append_chunk(&crate::record::TxnChunkRecord {
                txn_id: TxnId::new(44),
                chunk_no: 0,
                mutations: vec![RowMutation {
                    table: TableId::new(1),
                    row_id: RowId::new(0),
                    op: MutationOp::Put(Row::new(vec![Value::Int64(7)])),
                }],
            })
            .unwrap();
        drop(w_torn);
        let (name_t, mut data_t) = last_segment(&vfs_torn);
        let h_t = SegmentHeader::parse(&data_t).unwrap();
        let mut torn_pair = h_t.frame(
            &crate::codec::encode_catalog_and_txn_commit(
                &cat,
                &crate::record::TxnCommitRecord {
                    commit_ts: Timestamp::new(3),
                    txn_id: TxnId::new(44),
                    catalog_version: CatalogVersion::new(1),
                    chunk_count: 1,
                    chunks_crc: crate::codec::accumulate_chunks_crc(0, tcrc),
                    mutations: Vec::new(),
                },
            ),
            Timestamp::new(1),
        );
        let last_b = torn_pair.len() - 1;
        torn_pair[last_b] ^= 0xff;
        data_t.extend_from_slice(&torn_pair);
        vfs_torn.overwrite(&name_t, data_t);
        let scan_t = read_wal(&vfs_torn, Timestamp::ZERO).unwrap();
        assert_eq!(timestamps(&scan_t), vec![1]);
        assert!(scan_t.torn_tail);
    }

    /// An `Error::Io` from `Vfs::open_read` while scanning a covered WAL segment for cross-segment
    /// `TxnChunk` frames must propagate as `Error::Io`, never silently skip the segment and later
    /// report false `Error::WalCorrupted` on missing chunks — while a covered segment legitimately
    /// unlinked between `list` and `open_read` (during online `VERIFY`) is skipped cleanly.
    #[test]
    fn covered_segment_chunk_scan_propagates_open_read_io_error() {
        struct FailOpenSegmentVfs {
            inner: SimVfs,
            fail_name: String,
            simulate_pruned: bool,
        }
        impl Vfs for FailOpenSegmentVfs {
            fn create(&self, name: &str) -> Result<Box<dyn VfsFile>> {
                self.inner.create(name)
            }
            fn open(&self, name: &str) -> Result<Box<dyn VfsFile>> {
                self.inner.open(name)
            }
            fn open_read(&self, name: &str) -> Result<Box<dyn crate::vfs::VfsReadFile>> {
                if name == self.fail_name {
                    if self.simulate_pruned {
                        self.inner.remove(name)?;
                    }
                    return Err(Error::Io(Box::new(rizzdb_core::IoError {
                        op: "open_read",
                        file: name.to_owned(),
                        message: if self.simulate_pruned {
                            "pruned covered WAL segment".to_owned()
                        } else {
                            "injected EIO on covered WAL segment".to_owned()
                        },
                    })));
                }
                self.inner.open_read(name)
            }
            fn rename(&self, from: &str, to: &str) -> Result<()> {
                self.inner.rename(from, to)
            }
            fn remove(&self, name: &str) -> Result<()> {
                self.inner.remove(name)
            }
            fn exists(&self, name: &str) -> Result<bool> {
                self.inner.exists(name)
            }
            fn list(&self) -> Result<Vec<String>> {
                self.inner.list()
            }
            fn sync_dir(&self) -> Result<()> {
                self.inner.sync_dir()
            }
            fn random_u64(&self) -> u64 {
                self.inner.random_u64()
            }
            fn lock(&self) -> Result<Box<dyn crate::vfs::VfsLock>> {
                self.inner.lock()
            }
            fn export(&self, name: &str, len: u64, dest: &dyn Vfs, to: &str) -> Result<u64> {
                self.inner.export(name, len, dest, to)
            }
        }

        let vfs = SimVfs::new(8116);
        let mut w = WalWriter::create(Arc::new(vfs.clone()), Timestamp::new(1), 220).unwrap();
        // Segment 1 holds commit ts=1 and a chunk for txn 99; rollover forces ts=2 into segment 2.
        w.append(&rec(1, 10)).unwrap();
        w.append_chunk(&crate::record::TxnChunkRecord {
            txn_id: TxnId::new(99),
            chunk_no: 0,
            mutations: vec![RowMutation {
                table: TableId::new(0),
                row_id: RowId::new(1),
                op: MutationOp::Put(Row::new(vec![Value::text(&"a".repeat(120))])),
            }],
        })
        .unwrap();
        w.append(&rec(2, 10)).unwrap();
        w.sync_point().unwrap().sync().unwrap();
        drop(w);

        let segs = list_segments(&vfs).unwrap();
        assert!(segs.len() >= 2, "expected rollover across >= 2 segments");
        let covered_name = segs[0].1.clone();

        // Reading after `ts = 1` marks segment 0 as covered; when `open_read` fails with `EIO` on
        // an existing segment, `WalReader` must propagate `Error::Io`.
        let wrapped = FailOpenSegmentVfs {
            inner: vfs.clone(),
            fail_name: covered_name.clone(),
            simulate_pruned: false,
        };
        let err = read_wal(&wrapped, Timestamp::new(1)).unwrap_err();
        assert!(
            matches!(err, Error::Io(ref io) if io.op == "open_read"),
            "expected Error::Io(open_read), got {err:?}"
        );

        // When the covered segment is concurrently pruned (absent when checked via `exists`),
        // `WalReader` skips it cleanly and still reads segment 1 (`ts = 2`).
        let pruned = FailOpenSegmentVfs {
            inner: vfs,
            fail_name: covered_name,
            simulate_pruned: true,
        };
        let scan = read_wal(&pruned, Timestamp::new(1)).unwrap();
        assert_eq!(timestamps(&scan), vec![2]);
    }
}

/// Regression tests for the torn-tail rules, a CRC-valid frame after a tear that does not
/// decode, and an older (segment format 6, payload format 5) or newer WAL in a directory
/// without a valid manifest.
#[cfg(test)]
mod review_b4_tests {
    use super::*;
    use crate::record::{CommitRecord, MutationOp, RowMutation};
    use crate::sim::SimVfs;
    use rizzdb_core::{CatalogVersion, Row, RowId, TableId, TxnId, Value};

    fn rec(ts: u64) -> Record {
        Record::Commit(CommitRecord {
            commit_ts: Timestamp::new(ts),
            txn_id: TxnId::new(ts),
            catalog_version: CatalogVersion::new(1),
            mutations: vec![RowMutation {
                table: TableId::ZERO,
                row_id: RowId::new(ts),
                op: MutationOp::Put(Row::new(vec![Value::text(&"x".repeat(200))])),
            }],
        })
    }

    fn put(vfs: &SimVfs, name: &str, bytes: &[u8]) {
        let mut f = vfs.create(name).unwrap();
        f.append(bytes).unwrap();
        f.sync().unwrap();
        drop(f);
        vfs.sync_dir().unwrap();
    }

    fn put_segment(vfs: &SimVfs, ts: u64, bytes: &[u8]) -> String {
        let name = segment_name(Timestamp::new(ts));
        put(vfs, &name, bytes);
        name
    }

    /// The payload of `rec(ts)` with its format byte set to `format`.
    fn payload_as(ts: u64, format: u8) -> Vec<u8> {
        let mut p = encode_record(&rec(ts));
        p[0] = format;
        p
    }

    /// A format 6 segment with the records `from..=to` in payload format `payload`.
    fn seg_as(h: &SegmentHeader, from: u64, to: u64, payload: u8) -> Vec<u8> {
        let mut b = h.encode();
        for ts in from..=to {
            b.extend_from_slice(&h.frame(&payload_as(ts, payload), Timestamp::new(ts - 1)));
        }
        b
    }

    fn seg(h: &SegmentHeader, from: u64, to: u64) -> Vec<u8> {
        seg_as(h, from, to, FORMAT_VERSION)
    }

    fn ts_of(scan: &WalScan) -> Vec<u64> {
        scan.entries
            .iter()
            .map(|e| e.record.commit_ts().get())
            .collect()
    }

    /// A catalog record at `ts` with change tag `tag` in payload format 6.
    fn catalog(ts: u64, tag: u8) -> Vec<u8> {
        let mut p = vec![FORMAT_VERSION, KIND_CATALOG, KIND_VERSION];
        p.extend_from_slice(&ts.to_le_bytes());
        p.extend_from_slice(&1u64.to_le_bytes());
        p.push(tag);
        p.extend_from_slice(&0u32.to_le_bytes());
        p
    }

    /// A commit at `ts` with payload format byte 7 (a newer binary's).
    fn payload_7(ts: u64) -> Vec<u8> {
        payload_as(ts, FORMAT_VERSION + 1)
    }

    /// A partially written last frame, cut at every byte (len field, CRC, synced field,
    /// payload), with or without a zero tail (preallocation), is a torn tail.
    #[test]
    fn partial_last_frame_at_every_cut_is_a_torn_tail() {
        let h = SegmentHeader::new(Timestamp::new(1), 77);
        let full = seg(&h, 1, 3);
        let base = seg(&h, 1, 2).len();
        for cut in base + 1..full.len() {
            for zeros in [0usize, 4096] {
                let vfs = SimVfs::new(1);
                let mut b = full[..cut].to_vec();
                b.extend(std::iter::repeat_n(0u8, zeros));
                put_segment(&vfs, 1, &b);
                let scan = read_wal(&vfs, Timestamp::ZERO)
                    .unwrap_or_else(|e| panic!("cut {cut} zeros {zeros}: {e:?}"));
                assert_eq!(ts_of(&scan), vec![1, 2], "cut {cut}");
                let only_zero = b[base..].iter().all(|x| *x == 0);
                assert_eq!(scan.torn_tail, !only_zero, "cut {cut} zeros {zeros}");
            }
        }
    }

    /// A frame with one stale zero byte (sector-torn), followed by a zero tail, is a torn tail;
    /// so is a torn length field.
    #[test]
    fn sector_torn_frames_and_torn_len_are_torn_tails() {
        let h = SegmentHeader::new(Timestamp::new(1), 77);
        let full = seg(&h, 1, 3);
        let base = seg(&h, 1, 2).len();
        // Every non-zero byte of the length, CRC, `synced_through` and payload (a zero byte
        // left as it is would not tear the frame).
        let holes: Vec<usize> = (base..full.len()).filter(|i| full[*i] != 0).collect();
        assert!(holes.len() > 200, "{}", holes.len());
        for hole in holes {
            let vfs = SimVfs::new(1);
            let mut b = full.clone();
            b[hole] = 0;
            b.extend_from_slice(&[0; 512]);
            put_segment(&vfs, 1, &b);
            let scan = read_wal(&vfs, Timestamp::ZERO).unwrap();
            assert_eq!(
                (ts_of(&scan), scan.torn_tail),
                (vec![1, 2], true),
                "hole {hole}"
            );
        }
        let vfs = SimVfs::new(1);
        let mut b = full;
        b[base + 2] = 0xff;
        b[base + 3] = 0xff;
        put_segment(&vfs, 1, &b);
        let scan = read_wal(&vfs, Timestamp::ZERO).unwrap();
        assert_eq!((ts_of(&scan), scan.torn_tail), (vec![1, 2], true));
    }

    /// The same tear in an earlier segment stays corruption.
    #[test]
    fn tear_in_an_earlier_segment_is_corruption() {
        let h = SegmentHeader::new(Timestamp::new(1), 77);
        let full = seg(&h, 1, 3);
        let vfs = SimVfs::new(1);
        put_segment(&vfs, 1, &full[..full.len() - 5]);
        let h2 = SegmentHeader::new(Timestamp::new(3), 78);
        put_segment(&vfs, 3, &seg(&h2, 3, 4));
        assert!(matches!(
            read_wal(&vfs, Timestamp::ZERO),
            Err(Error::WalCorrupted(_))
        ));
    }

    /// A stale frame of another salt (another segment's) is not CRC-valid here: a tear.
    #[test]
    fn stale_frame_of_another_salt_is_a_tear() {
        let h = SegmentHeader::new(Timestamp::new(1), 77);
        let other = SegmentHeader::new(Timestamp::new(1), 99);
        let mut b = seg(&h, 1, 2);
        b.extend_from_slice(&other.frame(&encode_record(&rec(3)), Timestamp::ZERO));
        let vfs = SimVfs::new(1);
        put_segment(&vfs, 1, &b);
        let scan = read_wal(&vfs, Timestamp::ZERO).unwrap();
        assert_eq!((ts_of(&scan), scan.torn_tail), (vec![1, 2], true));
    }

    /// A CRC-valid last frame of an unknown kind or kind version is corruption, not a tear.
    #[test]
    fn unknown_kind_last_frame_is_corruption() {
        let h = SegmentHeader::new(Timestamp::new(1), 77);
        for (kind, kv) in [
            (3u8, 1u8),
            (1, 9),
            (KIND_CATALOG, CATALOG_KIND_VERSION_11 + 1),
        ] {
            let mut b = seg(&h, 1, 2);
            let mut p = vec![FORMAT_VERSION, kind, kv];
            p.extend_from_slice(&3u64.to_le_bytes());
            p.extend_from_slice(&[0; 16]);
            b.extend_from_slice(&h.frame(&p, Timestamp::new(2)));
            let vfs = SimVfs::new(1);
            put_segment(&vfs, 1, &b);
            assert!(
                matches!(read_wal(&vfs, Timestamp::ZERO), Err(Error::WalCorrupted(_))),
                "kind {kind} kind_version {kv}"
            );
        }
    }

    /// L1: frame 3 torn, then a CRC-valid frame 4 whose `synced_through` (3) covers it. A
    /// decodable one breaks the torn-group rule (corruption, unchanged); so does one that does
    /// not decode (a tag 1 or 7 catalog record), which was taken for a torn group losing
    /// nothing; one of another payload format (0–5, 7, 255) is `UnsupportedFormat` (the
    /// second decode site).
    #[test]
    fn crc_valid_frame_after_a_tear_that_does_not_decode() {
        let h = SegmentHeader::new(Timestamp::new(1), 77);
        let mut cases = vec![
            ("decodable".to_owned(), encode_record(&rec(4)), None),
            ("tag 1".to_owned(), catalog(4, 1), None),
            ("tag 7".to_owned(), catalog(4, 7), None),
        ];
        for found in [0u8, 1, 2, 3, 4, 5, 6, 7, 8, FORMAT_VERSION + 1, 255] {
            cases.push((
                format!("payload {found}"),
                payload_as(4, found),
                Some(found),
            ));
        }
        for (what, payload, unsupported) in cases {
            let mut b = seg(&h, 1, 3);
            let base = seg(&h, 1, 2).len();
            b[base + 30] ^= 0xff;
            b.extend_from_slice(&h.frame(&payload, Timestamp::new(3)));
            let vfs = SimVfs::new(1);
            let name = put_segment(&vfs, 1, &b);
            match (read_wal(&vfs, Timestamp::ZERO), unsupported) {
                (Err(Error::UnsupportedFormat(u)), Some(f))
                    if u.kind == rizzdb_core::FormatKind::RecordPayload
                        && u.expected == u32::from(FORMAT_VERSION) =>
                {
                    assert_eq!((u.file, u.found), (name, u32::from(f)), "{what}");
                }
                (Err(Error::WalCorrupted(c)), None) => {
                    assert_eq!(c.offset, base as u64, "{what}: at the torn frame");
                }
                (other, _) => panic!("{what}: {other:?}"),
            }
        }
        // A frame 4 not covered by a sync of frame 3 (`synced_through` 2) is still a torn group.
        let mut b = seg(&h, 1, 3);
        let base = seg(&h, 1, 2).len();
        b[base + 30] ^= 0xff;
        b.extend_from_slice(&h.frame(&encode_record(&rec(4)), Timestamp::new(2)));
        let vfs = SimVfs::new(1);
        put_segment(&vfs, 1, &b);
        let scan = read_wal(&vfs, Timestamp::ZERO).unwrap();
        assert_eq!(
            (ts_of(&scan), scan.torn_tail, scan.lost_after_tear),
            (vec![1, 2], true, 1)
        );
    }

    /// Every CRC-valid frame of a format 6 segment holds data, whatever its payload byte
    /// (no payload filter, so payload 4 and below too); a frame of another salt does
    /// not.
    #[test]
    fn format_6_frames_hold_data_whatever_their_payload() {
        let h = SegmentHeader::new(Timestamp::new(1), 77);
        let mut undecodable = h.encode();
        undecodable.extend_from_slice(&h.frame(&catalog(1, 1), Timestamp::ZERO));
        assert!(segment_holds_data(&undecodable), "tag 1");
        for payload in [0u8, 1, 4, 5, 6, 7, 255] {
            assert!(
                segment_holds_data(&seg_as(&h, 1, 3, payload)),
                "payload {payload}"
            );
        }
        let older = seg_as(&h, 1, 3, 5);
        let other = SegmentHeader::new(Timestamp::new(1), 78);
        let mut resalted = other.encode();
        resalted.extend_from_slice(&older[HEADER_LEN..]);
        assert!(!segment_holds_data(&resalted));
    }

    /// The directory of a database whose manifests are all invalid: a junk `<1>.sys`, a
    /// CRC-invalid `MANIFEST-1`, and the WAL segment `segment` if given.
    fn manifestless(segment: Option<&[u8]>) -> SimVfs {
        let vfs = SimVfs::new(5);
        put(
            &vfs,
            &crate::files::file_name(crate::files::FileId(1), crate::files::FileKind::System),
            b"junk system file",
        );
        let mut manifest = crate::manifest::MANIFEST_V10_MAGIC.to_vec();
        manifest.extend_from_slice(&[0xab; 40]);
        put(&vfs, &crate::checkpoint::manifest_name(1), &manifest);
        if let Some(bytes) = segment {
            put_segment(&vfs, 1, bytes);
        }
        vfs
    }

    fn snapshot(vfs: &SimVfs) -> Vec<(String, Vec<u8>)> {
        vfs.list()
            .unwrap()
            .into_iter()
            .map(|n| {
                let data = vfs.open(&n).unwrap().read_all().unwrap();
                (n, data)
            })
            .collect()
    }

    /// `Engine::create` (`bootstrap`) refuses `vfs` as a database and removes or changes no
    /// file; recovery's plan (`Engine::open`) fails with `expected`, and changes nothing.
    fn assert_refused(vfs: &SimVfs, expected: impl Fn(&Error) -> bool) {
        let files = snapshot(vfs);
        let shared: Arc<dyn Vfs> = Arc::new(vfs.clone());
        assert!(matches!(
            crate::checkpoint::bootstrap(Arc::clone(&shared)).map(|_| ()),
            Err(Error::DatabaseExists)
        ));
        assert_eq!(snapshot(vfs), files, "create removed nothing");
        match crate::recovery::plan(&shared) {
            Err(e) => assert!(expected(&e), "{e:?}"),
            Ok(_) => panic!("a plan"),
        }
        assert_eq!(snapshot(vfs), files, "open changed nothing");
    }

    /// A WAL with older payload format 5 frames in a format 6 segment without a valid
    /// manifest holds data: `create` refuses it, and `open` returns `ManifestMissing`.
    #[test]
    fn a_manifestless_wal_of_an_older_payload_is_refused_and_kept() {
        let h = SegmentHeader::new(Timestamp::new(1), 77);
        let vfs = manifestless(Some(&seg_as(&h, 1, 3, 5)));
        assert_refused(&vfs, |e| matches!(e, Error::ManifestMissing));
    }

    /// A newer binary's payload in a format 6 segment without a valid manifest holds data
    /// (`ManifestMissing`), and is kept.
    #[test]
    fn a_manifestless_newer_payload_wal_is_refused_and_kept() {
        let h = SegmentHeader::new(Timestamp::new(1), 77);
        let mut b = h.encode();
        for ts in 1..=2 {
            b.extend_from_slice(&h.frame(&payload_7(ts), Timestamp::new(ts - 1)));
        }
        let vfs = manifestless(Some(&b));
        assert_refused(&vfs, |e| matches!(e, Error::ManifestMissing));
    }

    /// M1: a current WAL whose frames do not decode (tag 1), or a leftover `.seg` file above
    /// id 1 (an older database's projection file), without a valid manifest: `create` refuses
    /// and keeps it, `open` says `ManifestMissing`. A `.seg` named 1 alone is not data.
    #[test]
    fn manifestless_undecodable_wal_and_seg_files_hold_data() {
        let h = SegmentHeader::new(Timestamp::new(1), 77);
        let mut b = h.encode();
        b.extend_from_slice(&h.frame(&catalog(1, 1), Timestamp::ZERO));
        let vfs = manifestless(Some(&b));
        assert_refused(&vfs, |e| matches!(e, Error::ManifestMissing));
        let vfs = manifestless(None);
        put(
            &vfs,
            "00000000000000000005.seg",
            b"an older projection file",
        );
        assert_refused(&vfs, |e| matches!(e, Error::ManifestMissing));
        let vfs = manifestless(None);
        put(&vfs, "00000000000000000001.seg", b"x");
        assert!(!crate::checkpoint::holds_data(&vfs, &vfs.list().unwrap()).unwrap());
        assert!(matches!(
            crate::recovery::plan(&(Arc::new(vfs.clone()) as Arc<dyn Vfs>)),
            Err(Error::NotADatabase)
        ));
    }

    /// A `Vfs` wrapper that rejects read-write `open()` calls so read-only WAL inspection
    /// paths are proven to open segments via `open_read()` (`O_RDONLY`).
    struct ReadOnlyOpenVfs(SimVfs);

    impl Vfs for ReadOnlyOpenVfs {
        fn create(&self, name: &str) -> Result<Box<dyn VfsFile>> {
            self.0.create(name)
        }
        fn open(&self, name: &str) -> Result<Box<dyn VfsFile>> {
            Err(Error::io(
                "open",
                name.to_owned(),
                "read-write open forbidden during read-only WAL inspection".to_owned(),
            ))
        }
        fn open_read(&self, name: &str) -> Result<Box<dyn crate::vfs::VfsReadFile>> {
            self.0.open_read(name)
        }
        fn list(&self) -> Result<Vec<String>> {
            self.0.list()
        }
        fn rename(&self, from: &str, to: &str) -> Result<()> {
            self.0.rename(from, to)
        }
        fn remove(&self, name: &str) -> Result<()> {
            self.0.remove(name)
        }
        fn sync_dir(&self) -> Result<()> {
            self.0.sync_dir()
        }
        fn random_u64(&self) -> u64 {
            self.0.random_u64()
        }
        fn lock(&self) -> Result<Box<dyn crate::vfs::VfsLock>> {
            self.0.lock()
        }
        fn exists(&self, name: &str) -> Result<bool> {
            self.0.exists(name)
        }
        fn export(&self, name: &str, len: u64, dest: &dyn Vfs, to: &str) -> Result<u64> {
            self.0.export(name, len, dest, to)
        }
    }

    #[test]
    fn read_only_wal_inspection_uses_open_read_only() {
        let sim = SimVfs::new(42);
        let shared: Arc<dyn Vfs> = Arc::new(sim.clone());
        let mut wal = WalWriter::create(shared, Timestamp::new(1), 256).unwrap();
        for ts in 1..=4 {
            wal.append(&rec(ts)).unwrap();
        }
        drop(wal);

        let ro_vfs = ReadOnlyOpenVfs(sim);
        assert!(crate::checkpoint::holds_data(&ro_vfs, &ro_vfs.list().unwrap()).unwrap());
        assert!(
            previous_salt(&ro_vfs, Timestamp::new(100))
                .unwrap()
                .is_some()
        );

        let mut reader = WalReader::new(&ro_vfs, Timestamp::ZERO).unwrap();
        let mut count = 0usize;
        while let Some(seg) = reader.next_segment().unwrap() {
            count += seg.entries.len();
        }
        assert_eq!(count, 4);

        let mut reader2 = WalReader::new(&ro_vfs, Timestamp::ZERO).unwrap();
        let (frames, last) = reader2.count_remaining_frames().unwrap();
        assert_eq!(frames, 4);
        assert_eq!(last, Some(Timestamp::new(4)));
    }

    struct BoundedReadFile {
        inner: Box<dyn VfsReadFile>,
        max_read: usize,
    }

    impl VfsReadFile for BoundedReadFile {
        fn len(&self) -> Result<u64> {
            self.inner.len()
        }
        fn read_at(&self, offset: u64, len: usize) -> Result<Vec<u8>> {
            assert!(
                len <= self.max_read,
                "single WAL read_at({offset}, {len}) exceeded bound {}",
                self.max_read
            );
            self.inner.read_at(offset, len)
        }
        fn read_all(&self) -> Result<Vec<u8>> {
            panic!("whole-segment read_all() is forbidden in streaming WAL replay and probes");
        }
    }

    struct BoundedReadVfs {
        inner: SimVfs,
        max_read: usize,
    }

    impl Vfs for BoundedReadVfs {
        fn create(&self, name: &str) -> Result<Box<dyn VfsFile>> {
            self.inner.create(name)
        }
        fn open(&self, name: &str) -> Result<Box<dyn VfsFile>> {
            self.inner.open(name)
        }
        fn open_read(&self, name: &str) -> Result<Box<dyn VfsReadFile>> {
            Ok(Box::new(BoundedReadFile {
                inner: self.inner.open_read(name)?,
                max_read: self.max_read,
            }))
        }
        fn list(&self) -> Result<Vec<String>> {
            self.inner.list()
        }
        fn rename(&self, from: &str, to: &str) -> Result<()> {
            self.inner.rename(from, to)
        }
        fn remove(&self, name: &str) -> Result<()> {
            self.inner.remove(name)
        }
        fn sync_dir(&self) -> Result<()> {
            self.inner.sync_dir()
        }
        fn random_u64(&self) -> u64 {
            self.inner.random_u64()
        }
        fn lock(&self) -> Result<Box<dyn crate::vfs::VfsLock>> {
            self.inner.lock()
        }
        fn exists(&self, name: &str) -> Result<bool> {
            self.inner.exists(name)
        }
        fn export(&self, name: &str, len: u64, dest: &dyn Vfs, to: &str) -> Result<u64> {
            self.inner.export(name, len, dest, to)
        }
    }

    #[test]
    fn streaming_wal_reader_and_holds_data_bound_single_read_size() {
        // Preallocated empty 2 MiB segment: holds_data must return false without reading > 1 MiB.
        let empty_sim = SimVfs::new(101);
        let empty_shared: Arc<dyn Vfs> = Arc::new(empty_sim.clone());
        let wal_empty =
            WalWriter::create_with(empty_shared, Timestamp::new(1), 2 << 20, true).unwrap();
        drop(wal_empty);
        let bounded_empty = BoundedReadVfs {
            inner: empty_sim,
            max_read: WAL_READ_WINDOW,
        };
        assert!(
            !crate::checkpoint::holds_data(&bounded_empty, &bounded_empty.list().unwrap()).unwrap()
        );

        // Multi-segment WAL with preallocated zero tail + torn-group suffix: stream with a tiny
        // 64-byte window (max single read 256 bytes << 2 MiB file length) and verify exact match.
        let sim = SimVfs::new(102);
        let shared: Arc<dyn Vfs> = Arc::new(sim.clone());
        let mut wal = WalWriter::create_with(shared, Timestamp::new(1), 2 << 20, true).unwrap();
        for ts in 1..=6 {
            wal.append(&rec(ts)).unwrap();
        }
        // Append two unsynced group-commit frames (7 and 8), then corrupt frame 7's CRC so frame 8
        // becomes a valid lost_after_tear frame in the last segment.
        let (_, seg_name) = list_segments(&sim).unwrap().pop().unwrap();
        let end_of_6 = frames_end(&sim, &seg_name).unwrap() as usize;
        wal.append_unsynced(&rec(7)).unwrap();
        wal.append_unsynced(&rec(8)).unwrap();
        wal.sync_point().unwrap().sync().unwrap();
        drop(wal);

        let mut raw = sim.open_read(&seg_name).unwrap().read_all().unwrap();
        raw[end_of_6 + 4] ^= 0x55; // break frame 7's CRC
        sim.remove(&seg_name).unwrap();
        let mut f = sim.create(&seg_name).unwrap();
        f.append(&raw).unwrap();
        f.sync().unwrap();
        sim.sync_dir().unwrap();

        let expected = read_wal(&sim, Timestamp::new(2)).unwrap();
        assert_eq!(expected.entries.len(), 4);
        assert!(expected.torn_tail);
        assert_eq!(expected.lost_after_tear, 1);

        let tiny_bounded = BoundedReadVfs {
            inner: sim,
            max_read: 512,
        };
        assert!(
            file_holds_data_windowed(&*tiny_bounded.open_read(&seg_name).unwrap(), 64).unwrap()
        );
        let mut reader = WalReader::with_window_size(&tiny_bounded, Timestamp::new(2), 64).unwrap();
        let mut streamed = Vec::new();
        while let Some(entry) = reader.next_entry().unwrap() {
            streamed.push(entry);
        }
        assert_eq!(streamed, expected.entries);
        assert!(reader.torn_tail());
        assert_eq!(reader.lost_after_tear(), 1);

        // Mid-segment count_remaining_frames also streams within the 256-byte read bound.
        let mut reader2 = WalReader::with_window_size(&tiny_bounded, Timestamp::ZERO, 64).unwrap();
        let first = reader2.next_entry().unwrap().unwrap();
        assert_eq!(first.record.commit_ts(), Timestamp::new(1));
        let (remaining, last_ts) = reader2.count_remaining_frames().unwrap();
        assert_eq!(remaining, 5); // frames 2..=6 before torn frame 7
        assert_eq!(last_ts, Some(Timestamp::new(6)));
    }

    #[test]
    fn paired_catalog_and_commit_frame_atomic_tear_rollover_and_count_remaining() {
        use crate::record::{CatalogChange, MutationOp, RowMutation};
        use rizzdb_core::{
            CatalogVersion, ColumnDef, DataType, Row, RowId, TableConstraints, TableDef, TableId,
            TableStorage, TxnId, Value,
        };

        let sim: Arc<dyn Vfs> = Arc::new(SimVfs::new(1));
        let def = TableDef {
            id: TableId::new(0),
            name: rizzdb_core::ObjectName::in_public("paired"),
            columns: vec![ColumnDef {
                name: "id".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            }],
            primary_key: vec![rizzdb_core::ColumnId::ZERO],
            primary_key_index: Some(rizzdb_core::IndexId::ZERO),
            storage: TableStorage::Lsm,
            evolution: Default::default(),
            constraints: TableConstraints::default(),
        };
        let cat = CatalogRecord {
            commit_ts: Timestamp::new(1),
            catalog_version: CatalogVersion::new(1),
            change: CatalogChange::CreateTable(def.clone()),
        };
        let commit = CommitRecord {
            commit_ts: Timestamp::new(2),
            txn_id: TxnId::new(1),
            catalog_version: CatalogVersion::new(1),
            mutations: vec![RowMutation {
                table: TableId::new(0),
                row_id: RowId::new(0),
                op: MutationOp::Put(Row::new(vec![Value::Int64(42)])),
            }],
        };

        let mut writer = WalWriter::create(Arc::clone(&sim), Timestamp::new(1), 1).unwrap();
        writer.append_pair(&cat, &commit).unwrap();
        writer.sync_point().unwrap().sync().unwrap();

        // Reading back yields Catalog(1) followed by Commit(2) in order.
        let mut reader = WalReader::new(&*sim, Timestamp::ZERO).unwrap();
        let e1 = reader.next_entry().unwrap().unwrap();
        let e2 = reader.next_entry().unwrap().unwrap();
        assert_eq!(e1.record, Record::Catalog(cat.clone()));
        assert_eq!(e2.record, Record::Commit(commit.clone()));
        assert!(reader.next_entry().unwrap().is_none());

        // `count_remaining_frames` accounts for BOTH records and `last_lost == Timestamp(2)`.
        let mut reader_cnt = WalReader::new(&*sim, Timestamp::ZERO).unwrap();
        let (cnt, last) = reader_cnt.count_remaining_frames().unwrap();
        assert_eq!(cnt, 2);
        assert_eq!(last, Some(Timestamp::new(2)));

        // Truncating ANY byte inside the single paired frame recovers ZERO records (never partial).
        let segs = list_segments(&*sim).unwrap();
        assert_eq!(segs.len(), 1);
        let seg_name = &segs[0].1;
        let full_bytes = {
            let f = sim.open_read(seg_name).unwrap();
            let len = f.len().unwrap() as usize;
            f.read_at(0, len).unwrap()
        };
        assert!(full_bytes.len() > HEADER_LEN + FRAME_HEADER);
        for cut in (HEADER_LEN + 1)..full_bytes.len() {
            let torn = SimVfs::new(cut as u64);
            let mut f = torn.create(seg_name).unwrap();
            f.append(&full_bytes[..cut]).unwrap();
            f.sync_data().unwrap();
            let mut r = WalReader::new(&torn, Timestamp::ZERO).unwrap();
            assert!(
                r.next_entry().unwrap().is_none(),
                "torn paired frame at byte {cut}/{} must yield 0 records",
                full_bytes.len()
            );
            assert!(r.torn_tail());
        }
    }
}

#[cfg(all(test, loom))]
mod loom_tests {
    use super::*;
    use crate::sync::check_model;

    struct ErrseqHandle {
        calls: AtomicU64,
        fail_on_call: Option<u64>,
    }

    impl SyncHandle for ErrseqHandle {
        fn sync_data(&self) -> Result<()> {
            let n = self.calls.fetch_add(1, Ordering::AcqRel) + 1;
            if self.fail_on_call == Some(n) {
                return Err(Error::io(
                    "sync_data",
                    "wal-loom.log".to_owned(),
                    "injected errseq sync error".to_owned(),
                ));
            }
            Ok(())
        }
    }

    /// ADR-0023 decision 2.3: two concurrent `SyncPoint::sync` calls on the same open file
    /// description never allow a post-error `Ok` (`errseq` consumed by the first `fdatasync`) to
    /// raise `durable` past a failed sync, and when all syncs succeed a higher point's completion
    /// lets a concurrent lower point skip redundant I/O while raising `durable` monotonically.
    #[test]
    fn loom_sync_point_errseq_failure_freezes_durable_and_skips_covered() {
        check_model(
            "wal_sync_point_errseq_failure_freezes_durable",
            3,
            4,
            || {
                let shared = Arc::new(WalShared::default());
                let handle: Arc<dyn SyncHandle> = Arc::new(ErrseqHandle {
                    calls: AtomicU64::new(0),
                    fail_on_call: Some(1),
                });
                let p1 = SyncPoint {
                    through: Timestamp::new(5),
                    file: Arc::clone(&handle),
                    shared: Arc::clone(&shared),
                };
                let p2 = SyncPoint {
                    through: Timestamp::new(8),
                    file: Arc::clone(&handle),
                    shared: Arc::clone(&shared),
                };
                let t1 = loom::thread::spawn(move || p1.sync());
                let t2 = loom::thread::spawn(move || p2.sync());
                let r1 = t1.join().unwrap();
                let r2 = t2.join().unwrap();
                assert!(matches!(r1, Err(Error::CommitOutcomeUnknown)));
                assert!(matches!(r2, Err(Error::CommitOutcomeUnknown)));
                assert!(shared.failed());
                assert_eq!(shared.durable.load(Ordering::Acquire), 0);
            },
        );

        check_model("wal_sync_point_higher_covers_lower", 3, 4, || {
            let shared = Arc::new(WalShared::default());
            let raw = Arc::new(ErrseqHandle {
                calls: AtomicU64::new(0),
                fail_on_call: None,
            });
            let handle: Arc<dyn SyncHandle> = raw.clone();
            let p_lo = SyncPoint {
                through: Timestamp::new(3),
                file: Arc::clone(&handle),
                shared: Arc::clone(&shared),
            };
            let p_hi = SyncPoint {
                through: Timestamp::new(7),
                file: handle,
                shared: Arc::clone(&shared),
            };
            let t_lo = loom::thread::spawn(move || p_lo.sync());
            let t_hi = loom::thread::spawn(move || p_hi.sync());
            assert_eq!(t_lo.join().unwrap().unwrap(), Timestamp::new(3));
            assert_eq!(t_hi.join().unwrap().unwrap(), Timestamp::new(7));
            assert_eq!(shared.durable.load(Ordering::Acquire), 7);
            let calls = raw.calls.load(Ordering::Acquire);
            assert!((1..=2).contains(&calls), "calls={calls}");
        });
    }

    /// Concurrent `SpareMaker` backoff callers racing on `take_skip` with `skip = 1` consume the
    /// single skip token at most once and never underflow to `u64::MAX`.
    #[test]
    fn loom_spare_take_skip_never_underflows_or_double_takes() {
        check_model("wal_spare_take_skip_never_underflows", 3, 4, || {
            let skip = Arc::new(AtomicU64::new(1));
            let s1 = Arc::clone(&skip);
            let s2 = Arc::clone(&skip);
            let a = loom::thread::spawn(move || take_skip(&s1));
            let b = loom::thread::spawn(move || take_skip(&s2));
            let taken = u64::from(a.join().unwrap()) + u64::from(b.join().unwrap());
            assert_eq!(taken, 1, "exactly one caller consumes the single skip");
            assert_eq!(skip.load(Ordering::Relaxed), 0);
            assert!(!take_skip(&skip));
        });
    }
}
