//! What a reader loads: an immutable view of one generation of the delta log, the memtable of
//! every LSM table (ADR-0035 decision 3).

use std::collections::VecDeque;
use std::sync::Arc;

use rizzdb_core::{
    BlobKind, BlobReader, BlobRef, Error, Json, Physical, PhysicalType, Result, Row, Timestamp,
    Value,
};

use crate::memtable::log::{Arena, BLOB_TAG_BIT, Chunk, RowSet, float_of};
use crate::memtable::runs::{MergedRun, RunEntry, RunMergePolicy, SortedRun, next_merge};
use crate::memtable::schema::MemSchema;

/// An immutable view of one generation of the delta log: the entries below `len` of the
/// writer's chunks, the runs indexing `[0, sealed)` and the arenas up to their lengths. Cheap
/// to clone (`Arc`s); never changes, whatever the writer appends later.
#[derive(Clone)]
pub struct DeltaRoot {
    /// The generation (a memtable switch starts the next one).
    pub generation: u64,
    /// The column types of the entries.
    pub schema: Arc<MemSchema>,
    pub(super) chunk_entries: usize,
    pub(super) chunks: Arc<[Arc<Chunk>]>,
    /// Entries published.
    pub(super) len: usize,
    /// Index over the entries `[0, sealed)`, in log order.
    pub(super) runs: Arc<[Arc<SortedRun>]>,
    pub(super) sealed: usize,
    /// The strings of `Text` values, by code.
    pub(super) text: Arena<Arc<str>>,
    pub(super) text_len: usize,
    pub(super) json: Arena<Json>,
    pub(super) json_len: usize,
    pub(super) bytes: Arena<Arc<[u8]>>,
    pub(super) bytes_len: usize,
    pub(super) i128s: Arena<i128>,
    pub(super) i128s_len: usize,
    pub(super) blobs: Arena<(BlobKind, BlobRef)>,
    pub(super) blobs_len: usize,
    /// Distinct `.blb` file ids referenced by this generation (`ADR-0089`).
    pub(super) blob_ids: Arc<[u64]>,
    /// Rows that may have an entry below `len` (a superset; exact for absent rows): the
    /// writer's [`RowSet`] shared, see its publication rule.
    pub(super) rows: RowSet,
    /// Bytes of the strings, JSON texts, byte payloads, i128s, and blob refs below the arenas'
    /// lengths.
    pub(super) value_bytes: usize,
}

impl std::fmt::Debug for DeltaRoot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeltaRoot")
            .field("generation", &self.generation)
            .field("len", &self.len)
            .field("sealed", &self.sealed)
            .field("runs", &self.runs.len())
            .finish_non_exhaustive()
    }
}

impl DeltaRoot {
    fn chunk(&self, i: usize) -> (&Chunk, usize) {
        debug_assert!(i < self.len, "entry {i} published");
        (&self.chunks[i / self.chunk_entries], i % self.chunk_entries)
    }

    /// `(row sequence, ts)` of entry `i`.
    pub(super) fn entry(&self, i: usize) -> (u64, u64) {
        let (chunk, j) = self.chunk(i);
        (chunk.row(j), chunk.ts(j))
    }

    /// Whether entry `i` is a row image (not a tombstone).
    pub(super) fn put(&self, i: usize) -> bool {
        let (chunk, j) = self.chunk(i);
        chunk.put(j)
    }

    /// The raw value of column `c` of entry `i` (`None`: NULL).
    pub(super) fn raw(&self, c: usize, i: usize) -> Option<u64> {
        let (chunk, j) = self.chunk(i);
        chunk.value(c, j)
    }

    /// The string of `Text` code `code`.
    pub(super) fn text(&self, code: u64) -> Arc<str> {
        let i = usize::try_from(code).expect("string codes fit in usize");
        debug_assert!(i < self.text_len, "string {code} published");
        self.text.get(i)
    }

    /// The JSON value of arena index `raw`.
    pub(super) fn json_value(&self, raw: u64) -> Json {
        debug_assert!((raw as usize) < self.json_len, "JSON {raw} published");
        self.json.get(raw as usize)
    }

    /// The raw byte value of arena index `raw`.
    pub(super) fn bytes_value(&self, raw: u64) -> Arc<[u8]> {
        debug_assert!((raw as usize) < self.bytes_len, "Bytes {raw} published");
        self.bytes.get(raw as usize)
    }

    /// The `i128` value of arena index `raw`.
    pub(super) fn i128_value(&self, raw: u64) -> i128 {
        debug_assert!((raw as usize) < self.i128s_len, "I128 {raw} published");
        self.i128s.get(raw as usize)
    }

    /// The out-of-row blob reference of tagged raw slot `raw`, if tagged.
    #[inline]
    pub(super) fn blob_value(&self, raw: u64) -> Option<(BlobKind, BlobRef)> {
        if raw & BLOB_TAG_BIT == 0 {
            return None;
        }
        let idx = (raw & !BLOB_TAG_BIT) as usize;
        debug_assert!(idx < self.blobs_len, "blob {idx} published");
        Some(self.blobs.get(idx))
    }

    /// Distinct `.blb` file ids referenced by this memtable generation (`ADR-0089`).
    #[must_use]
    pub fn blob_ids(&self) -> &[u64] {
        &self.blob_ids
    }

    /// Out-of-row blob reference at column `c` of put `entry`, if stored out of row.
    #[must_use]
    pub fn blob_of(&self, c: usize, entry: u32) -> Option<(BlobKind, BlobRef)> {
        let i = entry as usize;
        debug_assert!(self.put(i), "blob_of a put");
        let t = self.schema.types()[c].physical();
        if !matches!(
            t,
            PhysicalType::Text | PhysicalType::Json | PhysicalType::Bytes | PhysicalType::Array
        ) {
            return None;
        }
        let raw = self.raw(c, i)?;
        self.blob_value(raw)
    }

    /// Column `c` of entry `i` as an inline value (panics if the slot is an unresolved blob ref;
    /// callers that may read blobs use [`Self::row`] or [`Self::value_of_with_blobs`]).
    fn value(&self, c: usize, i: usize) -> Value {
        let Some(raw) = self.raw(c, i) else {
            return Value::Null;
        };
        let t = self.schema.types()[c];
        match t.physical() {
            // Two's complement of the appended value.
            #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
            PhysicalType::I16 => Value::from_physical(t, Physical::I16((raw as i64) as i16)),
            #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
            PhysicalType::I32 => Value::from_physical(t, Physical::I32((raw as i64) as i32)),
            #[allow(clippy::cast_possible_wrap)]
            PhysicalType::I64 => Value::from_physical(t, Physical::I64(raw as i64)),
            PhysicalType::I128 => Value::from_physical(t, Physical::I128(self.i128_value(raw))),
            PhysicalType::Interval => Value::Interval(rizzdb_core::Interval::from_le_bytes(
                self.i128_value(raw).to_le_bytes(),
            )),
            #[allow(clippy::cast_possible_truncation)]
            PhysicalType::F32 => Value::Float32(rizzdb_core::F32::new(f32::from_bits(raw as u32))),
            PhysicalType::F64 => Value::Float64(float_of(raw)),
            PhysicalType::Bool => Value::Bool(raw != 0),
            PhysicalType::Text => {
                debug_assert!(raw & BLOB_TAG_BIT == 0, "unresolved blob in value()");
                Value::Text(self.text(raw))
            }
            PhysicalType::Json => {
                debug_assert!(raw & BLOB_TAG_BIT == 0, "unresolved blob in value()");
                Value::Json(self.json_value(raw))
            }
            PhysicalType::Bytes => {
                debug_assert!(raw & BLOB_TAG_BIT == 0, "unresolved blob in value()");
                Value::Bytes(self.bytes_value(raw))
            }
            PhysicalType::Array => {
                debug_assert!(raw & BLOB_TAG_BIT == 0, "unresolved blob in value()");
                Value::Array(
                    rizzdb_core::ArrayVal::from_bytes(self.bytes_value(raw))
                        .expect("validated ArrayVal in memtable"),
                )
            }
        }
    }

    /// The tail `[sealed, len)` sorted by `(row, ts, index)`.
    fn sorted_tail(&self) -> Vec<RunEntry> {
        let mut tail: Vec<RunEntry> = (self.sealed..self.len)
            .map(|i| {
                let (row, ts) = self.entry(i);
                // Entry indexes fit in u32 (asserted by the writer).
                #[allow(clippy::cast_possible_truncation)]
                (row, ts, i as u32)
            })
            .collect();
        tail.sort_unstable();
        tail
    }

    /// Entries published: row versions, so at least the rows the generation holds.
    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether no entry is published.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Entries with `ts ≤ t` (binary search: the log is in ts order).
    pub fn entries_at_or_below(&self, t: Timestamp) -> usize {
        let (mut lo, mut hi) = (0, self.len);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.entry(mid).1 <= t.get() {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }

    /// The next merge of the tiered policy, if any: the first `fan_in` adjacent runs of one
    /// tier, merged (outside every lock, O(entries merged)).
    ///
    /// # Panics
    ///
    /// Panics if `policy.fan_in < 2`.
    pub fn merge_runs(&self, policy: RunMergePolicy) -> Option<MergedRun> {
        next_merge(&self.runs, self.generation, policy)
    }

    /// The newest entry of row `seq` with `ts ≤ at` (the tri-state an LSM source needs): `None`
    /// = no entry, `Some((t, None))` = a tombstone (the search stops in older sources),
    /// `Some((t, Some(e)))` = entry `e` (see [`DeltaRoot::values`]). An absent row costs one
    /// row-set test; else one pass over the tail (at most `tail_bound` entries) and one binary
    /// search per run, newest first.
    pub fn newest_at(&self, seq: u64, at: Timestamp) -> Option<(Timestamp, Option<u32>)> {
        if !self.rows.contains(seq) {
            return None;
        }
        let at = at.get();
        let in_tail = (self.sealed..self.len)
            .filter_map(|i| {
                let (row, ts) = self.entry(i);
                (row == seq && ts <= at).then_some((ts, i))
            })
            .max();
        // Log order = ts order: the tail is newer than every run, later runs newer than
        // earlier ones.
        let newest = in_tail.or_else(|| {
            self.runs
                .iter()
                .rev()
                .find_map(|r| r.newest(seq, at).map(|(_, ts, i)| (ts, i as usize)))
        })?;
        let (ts, i) = newest;
        // Entry indexes fit in u32 (asserted by the writer).
        #[allow(clippy::cast_possible_truncation)]
        let entry = self.put(i).then_some(i as u32);
        Some((Timestamp::new(ts), entry))
    }

    /// Builds a [`Row`] for put `entry`, preserving any out-of-row [`BlobRef`]s without reading
    /// `.blb` files (`ADR-0089`).
    #[must_use]
    pub fn row(&self, entry: u32) -> Row {
        let i = entry as usize;
        debug_assert!(self.put(i), "row of a put");
        let n = self.schema.types().len();
        if self.blobs_len == 0 {
            let values: Vec<Value> = (0..n).map(|c| self.value(c, i)).collect();
            return Row::new(values);
        }
        let mut values = Vec::with_capacity(n);
        let mut blobs = Vec::new();
        for c in 0..n {
            if let Some((kind, bref)) = self.blob_of(c, entry) {
                values.push(Value::Null);
                blobs.push((u16::try_from(c).expect("slot fits u16"), kind, bref));
            } else {
                values.push(self.value(c, i));
            }
        }
        if blobs.is_empty() {
            Row::new(values)
        } else {
            Row::with_blobs(values, blobs)
        }
    }

    /// Every column of entry `entry` (a put of this root, from [`DeltaRoot::newest_at`],
    /// [`DeltaRoot::versions_of`] or a [`DeltaCursor`]) as values; a `Row` is built from them.
    pub fn values(&self, entry: u32) -> Vec<Value> {
        let i = entry as usize;
        debug_assert!(self.put(i), "values of a put");
        (0..self.schema.types().len())
            .map(|c| self.value(c, i))
            .collect()
    }

    /// Column `c` of entry `entry` (a put of this root) as a value: what a columnar scan reads,
    /// one column at a time.
    pub fn value_of(&self, c: usize, entry: u32) -> Value {
        debug_assert!(self.put(entry as usize), "a value of a put");
        self.value(c, entry as usize)
    }

    /// Column `c` of entry `entry`, resolving an out-of-row [`BlobRef`] through `blobs` when
    /// needed (`ADR-0089`).
    pub fn value_of_with_blobs(
        &self,
        c: usize,
        entry: u32,
        blobs: Option<&dyn BlobReader>,
    ) -> Result<Value> {
        debug_assert!(self.put(entry as usize), "a value of a put");
        if let Some((kind, bref)) = self.blob_of(c, entry) {
            let reader = blobs.ok_or_else(|| {
                Error::storage_corrupted(
                    format!("{:020}.blb", bref.file_id),
                    bref.offset,
                    "out-of-row memtable blob read without a BlobReader",
                )
            })?;
            // blob-budget: storage leaf delegates to caller-supplied BudgetedBlobReader
            return reader.read_blob(kind, bref);
        }
        Ok(self.value(c, entry as usize))
    }

    /// Every entry of row `seq`, newest first: `(ts, None)` for a tombstone, `(ts, Some(entry))`
    /// for a put (`retained_values`).
    pub fn versions_of(&self, seq: u64) -> Vec<(Timestamp, Option<u32>)> {
        if !self.rows.contains(seq) {
            return Vec::new();
        }
        let mut out: Vec<(u64, u32)> = self
            .runs
            .iter()
            .flat_map(|r| {
                let e = r.entries();
                let from = e.partition_point(|x| x.0 < seq);
                e[from..]
                    .iter()
                    .take_while(|x| x.0 == seq)
                    .map(|x| (x.1, x.2))
            })
            .collect();
        out.extend((self.sealed..self.len).filter_map(|i| {
            let (row, ts) = self.entry(i);
            // Entry indexes fit in u32 (asserted by the writer).
            #[allow(clippy::cast_possible_truncation)]
            (row == seq).then_some((ts, i as u32))
        }));
        out.sort_unstable_by(|a, b| b.cmp(a));
        out.into_iter()
            .map(|(ts, i)| (Timestamp::new(ts), self.put(i as usize).then_some(i)))
            .collect()
    }

    /// The entries of the rows after `after` (all rows for `None`), in `(row ascending, ts
    /// descending)` order: a k-way merge of the runs and a sorted copy of the tail (flushes and
    /// LSM scans).
    pub fn cursor(&self, after: Option<u64>) -> DeltaCursor {
        DeltaCursor::new(self.clone(), after)
    }

    /// Heap bytes of this root's structures (counted against the write buffer): the chunks, the
    /// arenas and their values, the runs, the tail and the row set. An estimate from slot sizes
    /// and lengths, O(1) in the entries: per chunk 8 bytes per entry for `row` and for `ts`, one
    /// bit array (`put`), and per column 8 bytes per entry plus a validity bit array; per arena
    /// chunk one slot per entry; one run entry per entry; the row set's nodes and pages. The
    /// writer's interning map is counted as one 32-byte slot per string. An empty generation
    /// reports 0.
    pub fn heap_bytes(&self) -> usize {
        let ce = self.chunk_entries;
        let words = ce.div_ceil(64);
        let columns = self.schema.types().len();
        let chunk = 16 * ce + 8 * words + columns * (8 * ce + 8 * words);
        let arena_slot = std::mem::size_of::<crate::memtable::sync::SetOnce<Arc<str>>>()
            .max(std::mem::size_of::<crate::memtable::sync::SetOnce<Json>>())
            .max(std::mem::size_of::<crate::memtable::sync::SetOnce<Arc<[u8]>>>());
        let arenas =
            (self.text.chunks() + self.json.chunks() + self.bytes.chunks()) * ce * arena_slot
                + self.i128s.chunks()
                    * ce
                    * std::mem::size_of::<crate::memtable::sync::SetOnce<i128>>()
                + self.blobs.chunks()
                    * ce
                    * std::mem::size_of::<crate::memtable::sync::SetOnce<(BlobKind, BlobRef)>>()
                + self.value_bytes
                + 32 * self.text_len;
        let entry = std::mem::size_of::<RunEntry>();
        self.chunks.len() * chunk + arenas + self.len * entry + self.rows.heap_bytes()
    }

    /// Number of entries (= versions held).
    pub fn version_count(&self) -> usize {
        self.len
    }

    /// Tiers of the runs, in log order (statistics and tests).
    pub fn run_tiers(&self) -> Vec<u32> {
        self.runs.iter().map(|r| r.tier()).collect()
    }

    /// Entries not yet sealed into a run.
    pub fn tail_len(&self) -> usize {
        self.len - self.sealed
    }
}

/// A cursor over a root's entries in `(row ascending, ts descending)` order (see
/// [`DeltaRoot::cursor`]), yielding `(row sequence, ts, entry)` with `entry` `None` for a
/// tombstone. Owns its root (a clone) and a sorted copy of the tail.
pub struct DeltaCursor {
    root: DeltaRoot,
    tail: Box<[RunEntry]>,
    /// Per source (the runs, then the tail), the position of its next entry.
    pos: Vec<usize>,
    /// The current row's entries, newest first.
    pending: VecDeque<(u64, u64, u32)>,
}

impl DeltaCursor {
    fn new(root: DeltaRoot, after: Option<u64>) -> Self {
        let tail: Box<[RunEntry]> = root.sorted_tail().into();
        let start = |e: &[RunEntry]| after.map_or(0, |a| e.partition_point(|x| x.0 <= a));
        let mut pos: Vec<usize> = root.runs.iter().map(|r| start(r.entries())).collect();
        pos.push(start(&tail));
        Self {
            root,
            tail,
            pos,
            pending: VecDeque::new(),
        }
    }

    fn source(&self, s: usize) -> &[RunEntry] {
        match self.root.runs.get(s) {
            Some(r) => r.entries(),
            None => &self.tail,
        }
    }

    /// Gathers the next row's entries into `pending`; false at the end. Visits that row's
    /// entries only.
    fn gather(&mut self) -> bool {
        let row = (0..self.pos.len())
            .filter_map(|s| self.source(s).get(self.pos[s]).map(|e| e.0))
            .min();
        let Some(row) = row else {
            return false;
        };
        let mut entries = Vec::new();
        for s in 0..self.pos.len() {
            let src = self.source(s);
            let from = self.pos[s];
            let n = src[from..].iter().take_while(|e| e.0 == row).count();
            entries.extend_from_slice(&src[from..from + n]);
            self.pos[s] = from + n;
        }
        entries.sort_unstable_by_key(|e| std::cmp::Reverse(e.1));
        self.pending.extend(entries);
        true
    }
}

impl Iterator for DeltaCursor {
    type Item = (u64, Timestamp, Option<u32>);

    fn next(&mut self) -> Option<Self::Item> {
        if self.pending.is_empty() && !self.gather() {
            return None;
        }
        let (row, ts, i) = self.pending.pop_front()?;
        Some((
            row,
            Timestamp::new(ts),
            self.root.put(i as usize).then_some(i),
        ))
    }
}

impl std::fmt::Debug for DeltaCursor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeltaCursor")
            .field("root", &self.root)
            .field("pos", &self.pos)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::collections::BTreeMap;

    use proptest::prelude::*;
    use rizzdb_core::{DataType, RowId};

    use super::*;
    use crate::memtable::log::DeltaWriter;
    use crate::memtable::oracle::DeltaStore;

    pub(super) const TYPES: [DataType; 5] = [
        DataType::Int64,
        DataType::Text,
        DataType::Float64,
        DataType::Bool,
        DataType::Json,
    ];

    pub(super) fn id(n: u64) -> RowId {
        RowId::new(n)
    }

    pub(super) fn ts(n: u64) -> Timestamp {
        Timestamp::new(n)
    }

    /// The schema of the five types.
    pub(super) fn schema() -> Arc<MemSchema> {
        Arc::new(MemSchema::new(&TYPES))
    }

    /// Values of a column type; `text` is the alphabet of `Text` values.
    fn value_of(t: DataType, text: &'static str) -> BoxedStrategy<Value> {
        let v = match t {
            DataType::Int64 => prop_oneof![-4i64..4, Just(i64::MIN), Just(i64::MAX)]
                .prop_map(Value::Int64)
                .boxed(),
            DataType::Text => text.prop_map(|s| Value::text(&s)).boxed(),
            DataType::Float64 => prop_oneof![-2.0f64..2.0, Just(f64::NAN), Just(-0.0)]
                .prop_map(Value::float)
                .boxed(),
            DataType::Bool => any::<bool>().prop_map(Value::Bool).boxed(),
            DataType::Json => prop_oneof![Just("1"), Just("[true]"), Just("{\"a\":2}")]
                .prop_map(|j| Value::Json(Json::parse(j).unwrap()))
                .boxed(),
            t => unreachable!("{t:?} is not one of the test types"),
        };
        prop_oneof![1 => Just(Value::Null), 4 => v].boxed()
    }

    /// A row of the five types; `text` as in `value_of`.
    pub(super) fn row(text: &'static str) -> impl Strategy<Value = Vec<Value>> {
        TYPES.iter().map(|t| value_of(*t, text)).collect::<Vec<_>>()
    }

    pub(super) fn version() -> impl Strategy<Value = Option<Vec<Value>>> {
        prop_oneof![1 => Just(None), 3 => row("[a-f]{0,2}").prop_map(Some)]
    }

    /// One commit per element, at ts 6, 7, ...: distinct rows, each a version.
    pub(super) fn commits() -> impl Strategy<Value = Vec<BTreeMap<u64, Option<Vec<Value>>>>> {
        prop::collection::vec(
            prop::collection::btree_map(0u64..40, version(), 0..5),
            0..30,
        )
    }

    /// The rows of `root` visible at `t` (each row's newest entry at or below `t`, unless a
    /// tombstone), in row order, read through a cursor.
    pub(super) fn visible_at(root: &DeltaRoot, t: Timestamp) -> Vec<(u64, Vec<Value>)> {
        let mut out = Vec::new();
        let mut decided = None;
        for (row, vts, entry) in root.cursor(None) {
            if decided == Some(row) || vts > t {
                continue;
            }
            decided = Some(row);
            if let Some(e) = entry {
                out.push((row, root.values(e)));
            }
        }
        out
    }

    /// `newest_at`, `values`, `versions_of` and `cursor` of `root` equal the oracle `d` for
    /// every row and snapshot.
    fn check_lsm_reads(root: &DeltaRoot, d: &DeltaStore, last: u64) -> Result<(), TestCaseError> {
        let chains: BTreeMap<u64, Vec<crate::memtable::oracle::DeltaVersion>> =
            d.versions().map(|(r, chain)| (r.sequence, chain)).collect();
        let resolve = |v: Option<u32>| v.map(|e| root.values(e));
        for r in 0..42u64 {
            let chain = chains.get(&r).cloned().unwrap_or_default();
            for t in 0..=last + 1 {
                let expected = chain.iter().rev().find(|(vts, _)| vts.get() <= t).cloned();
                let got = root.newest_at(r, ts(t)).map(|(vt, e)| (vt, resolve(e)));
                prop_assert_eq!(got, expected, "row {} at {}", r, t);
            }
            let versions: Vec<_> = root
                .versions_of(r)
                .into_iter()
                .map(|(vt, e)| (vt, resolve(e)))
                .collect();
            let expected: Vec<_> = chain.iter().rev().cloned().collect();
            prop_assert_eq!(versions, expected, "versions of {}", r);
        }
        let flat: Vec<(u64, Timestamp, Option<Vec<Value>>)> = chains
            .iter()
            .flat_map(|(r, chain)| chain.iter().rev().map(move |(vt, v)| (*r, *vt, v.clone())))
            .collect();
        for after in std::iter::once(None).chain((0..43).map(Some)) {
            let got: Vec<_> = root
                .cursor(after)
                .map(|(r, vt, e)| (r, vt, resolve(e)))
                .collect();
            let expected: Vec<_> = flat
                .iter()
                .filter(|(r, _, _)| after.is_none_or(|a| *r > a))
                .cloned()
                .collect();
            prop_assert_eq!(got, expected, "cursor after {:?}", after);
        }
        for t in 0..=last + 1 {
            let expected: Vec<_> = d
                .visible_at(ts(t))
                .into_iter()
                .map(|(r, v)| (r.sequence, v))
                .collect();
            prop_assert_eq!(visible_at(root, ts(t)), expected, "visible at {}", t);
        }
        Ok(())
    }

    /// [`check_lsm_reads`] plus the counts: `version_count` and `entries_at_or_below`.
    fn check(root: &DeltaRoot, d: &DeltaStore, last: u64) -> Result<(), TestCaseError> {
        prop_assert_eq!(root.version_count(), d.version_count());
        check_lsm_reads(root, d, last)?;
        for t in 0..=last + 1 {
            let at_or_below = d
                .versions()
                .flat_map(|(_, chain)| chain)
                .filter(|(vts, _)| vts.get() <= t)
                .count();
            prop_assert_eq!(root.entries_at_or_below(ts(t)), at_or_below);
        }
        Ok(())
    }

    /// Applies every merge the policy offers; checks the tiered bound: at most `F − 1` runs
    /// per tier, tiers non-increasing in log order.
    pub(super) fn drain_merges(
        w: &mut DeltaWriter,
        policy: RunMergePolicy,
    ) -> Result<(), TestCaseError> {
        while let Some(m) = w.root().merge_runs(policy) {
            prop_assert!(w.install_merged_run(m));
        }
        let tiers = w.root().run_tiers();
        prop_assert!(tiers.windows(2).all(|t| t[0] >= t[1]), "{:?}", tiers);
        for t in &tiers {
            let n = tiers.iter().filter(|x| *x == t).count();
            prop_assert!(n < policy.fan_in, "tier {} has {} runs: {:?}", t, n, tiers);
        }
        let levels = tiers.first().map_or(1, |t| *t as usize + 1);
        prop_assert!(tiers.len() <= (policy.fan_in - 1) * levels);
        Ok(())
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 64, ..rizzdb_seed::proptest_config() })]

        /// The delta log answers every LSM memtable read like the oracle on random histories
        /// with seals and tiered run merges at random points (installed at once, later, or
        /// never), for every row and snapshot, from the final root and from roots loaded
        /// earlier; `heap_bytes` grows with the log.
        #[test]
        fn slow_delta_log_equals_the_oracle(
            chunk_entries in 1usize..=8,
            tail_bound in 1usize..=8,
            fan_in in 2usize..=4,
            commits in commits(),
            steps in prop::collection::vec(0u8..6, 30),
        ) {
            let mut w = DeltaWriter::new(schema(), 0, chunk_entries, tail_bound);
            let mut d = DeltaStore::new(&TYPES);
            let policy = RunMergePolicy { fan_in };
            let mut saved: Vec<(DeltaRoot, DeltaStore, u64)> = Vec::new();
            let mut pending: Vec<MergedRun> = Vec::new();
            let mut last = 5;
            let mut heap = w.root().heap_bytes();
            for (k, commit) in commits.iter().enumerate() {
                last = 6 + k as u64;
                for (r, v) in commit {
                    w.append(id(*r), ts(last), v.as_deref());
                    d.apply(id(*r), ts(last), v.as_deref());
                }
                let now = w.root().heap_bytes();
                prop_assert!(now >= heap, "heap bytes {} after {}", now, heap);
                heap = now;
                match steps[k] {
                    // Merge now.
                    0 | 1 => {
                        if let Some(m) = w.root().merge_runs(policy) {
                            prop_assert!(w.install_merged_run(m));
                        }
                    }
                    // Merge from this root, install after later commits (or never).
                    2 => pending.extend(w.root().merge_runs(policy)),
                    3 => {
                        for m in pending.drain(..) {
                            w.install_merged_run(m);
                        }
                    }
                    4 => saved.push((w.root(), d.clone(), last)),
                    _ => {}
                }
            }
            check(&w.root(), &d, last)?;
            for (root, d, last) in &saved {
                check(root, d, *last)?;
            }
            drain_merges(&mut w, policy)?;
            check(&w.root(), &d, last)?;
            prop_assert!(w.seal_stats().max_sorted <= tail_bound);
            prop_assert!(w.root().tail_len() < tail_bound);
        }
    }

    /// `heap_bytes` follows real sizes: 10 000 entries of five columns with distinct strings
    /// cost at least the chunk slots and the strings, and at most a few times that.
    #[test]
    fn heap_bytes_is_proportional() {
        let mut w = DeltaWriter::new(schema(), 0, 1_024, 1_024);
        let empty = w.root().heap_bytes();
        for n in 0..10_000u64 {
            let mut v = image(n);
            v[1] = Value::text(&format!("text value number {n:08}"));
            w.append(id(n), ts(6 + n), Some(&v));
        }
        let h = w.root().heap_bytes() - empty;
        // Per entry: row, ts (16 B), five columns (40 B), a 25-byte string, a run entry (24 B).
        let floor = 10_000 * (16 + 40 + 25 + 24);
        assert!(h >= floor && h <= 4 * floor, "{h} vs {floor}");
    }

    /// `heap_bytes` pinned exactly for small shapes, from the documented formula, so an
    /// accounting change cannot pass unnoticed. Tombstones only (no arena chunks, no value
    /// bytes); 64 entries per chunk (one bit-array word) and the five columns of `schema()`.
    #[test]
    fn heap_bytes_is_exact_for_small_shapes() {
        use crate::memtable::log::{INNER_BYTES, PAGE_BYTES};
        assert_eq!(std::mem::size_of::<RunEntry>(), 24);
        // Per chunk: `row` and `ts` 2 * 8 * 64, `put` 8, five columns of 8 * 64 + 8.
        let chunk = 2 * 8 * 64 + 8 + 5 * (8 * 64 + 8);
        assert_eq!(chunk, 3_632);
        let mut w = DeltaWriter::new(schema(), 0, 64, 1_024);
        assert_eq!(w.root().heap_bytes(), 0, "an empty generation");
        w.append(id(0), ts(6), None);
        // One chunk, one run entry, one page under one inner node (tests: 64 rows per page).
        let root = w.root();
        assert_eq!((root.rows.pages(), root.rows.inner_nodes()), (1, 1));
        assert_eq!(root.heap_bytes(), chunk + 24 + INNER_BYTES + PAGE_BYTES);
        for r in 1..64 {
            w.append(id(r), ts(6), None);
        }
        // One full chunk: still one chunk and one page, 64 run entries.
        let root = w.root();
        assert_eq!((root.rows.pages(), root.rows.inner_nodes()), (1, 1));
        assert_eq!(
            root.heap_bytes(),
            chunk + 64 * 24 + INNER_BYTES + PAGE_BYTES
        );
        w.append(id(64), ts(6), None);
        // The 65th entry opens a second chunk and a second page (same inner node: 2 slots).
        let root = w.root();
        assert_eq!((root.rows.pages(), root.rows.inner_nodes()), (2, 1));
        assert_eq!(
            root.heap_bytes(),
            2 * chunk + 65 * 24 + INNER_BYTES + 2 * PAGE_BYTES
        );
    }

    /// Review of 13b items 2–3 (2026-11-03): an LSM memtable gets sparse updates of old rows.
    /// The row set's heap follows the distinct rows touched, not the largest sequence: at most
    /// a page and one inner node per level per touched row, so ten times the rows cost about
    /// ten times the bytes, and a hundredfold wider spread adds only levels; dense rows share
    /// their pages and nodes.
    #[test]
    fn row_set_heap_follows_rows_touched() {
        use crate::memtable::log::{INNER_BYTES, PAGE_BYTES, RowSet};
        let set_of = |rows: &mut dyn Iterator<Item = u64>| {
            let mut w = DeltaWriter::new(schema(), 0, 64, 64);
            for r in rows {
                w.append(id(r), ts(6), None);
            }
            w.root()
        };
        let bytes = |rows: &RowSet| rows.heap_bytes();
        // Per touched row: one page plus one inner node per level.
        let per_row = |rows: &RowSet| PAGE_BYTES + INNER_BYTES * rows.height() as usize;
        for stride in [1_000_003u64, 100_000_007] {
            let small = set_of(&mut (0..1_000).map(|r| r * stride));
            let large = set_of(&mut (0..10_000).map(|r| r * stride));
            assert_eq!(small.rows.pages(), 1_000);
            assert_eq!(large.rows.pages(), 10_000);
            assert!(bytes(&small.rows) <= 1_000 * per_row(&small.rows));
            assert!(bytes(&large.rows) <= 10_000 * per_row(&large.rows));
            // Linear in the rows touched (the shared upper levels only make it cheaper).
            assert!(bytes(&large.rows) <= 11 * bytes(&small.rows));
            // The whole root: the row set does not dominate the entries by more than its path.
            let h = large.heap_bytes();
            assert!(h <= 10_000 * (100 + per_row(&large.rows)), "{h}");
        }
        // Dense rows: a page per 64 rows and about one inner node per page (2 slots in tests).
        let dense = set_of(&mut (0..64_000));
        assert_eq!(dense.rows.pages(), 1_000);
        assert!(
            bytes(&dense.rows) <= 1_000 * PAGE_BYTES + 1_100 * INNER_BYTES,
            "{}",
            bytes(&dense.rows)
        );
    }

    /// Row `r` spread over many `RowSet` pages (64 rows each in tests); ascending in `r`.
    fn spread(r: u64) -> u64 {
        r * r * 13 + r
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 64, ..rizzdb_seed::proptest_config() })]

        /// Bisect fix (2026-11-03): with rows spread over many row-set pages (added out of
        /// order), every row's newest entry at every snapshot equals the oracle's, from the
        /// final root (after run merges) and from a root loaded halfway, and the row set holds
        /// exactly the rows with an entry.
        #[test]
        fn sparse_rows_equal_the_oracle(
            chunk_entries in 1usize..=4,
            tail_bound in 1usize..=4,
            commits in commits(),
        ) {
            let mut w = DeltaWriter::new(schema(), 0, chunk_entries, tail_bound);
            let mut d = DeltaStore::new(&TYPES);
            let mut saved = None;
            let mut last = 5;
            for (k, commit) in commits.iter().enumerate() {
                last = 6 + k as u64;
                for (r, v) in commit {
                    w.append(id(spread(*r)), ts(last), v.as_deref());
                    d.apply(id(spread(*r)), ts(last), v.as_deref());
                }
                if k == commits.len() / 2 {
                    saved = Some((w.root(), d.clone(), last));
                }
            }
            drain_merges(&mut w, RunMergePolicy { fan_in: 2 })?;
            let root = w.root();
            let held: std::collections::BTreeSet<u64> =
                d.versions().map(|(r, _)| r.sequence).collect();
            for r in 0..42 {
                prop_assert_eq!(
                    root.rows.contains(spread(r)),
                    held.contains(&spread(r))
                );
            }
            prop_assert!(root.rows.pages() <= held.len());
            let check_newest = |root: &DeltaRoot, d: &DeltaStore, last: u64| {
                for t in 0..=last + 1 {
                    let expected: BTreeMap<u64, Option<Vec<Value>>> = d
                        .versions()
                        .filter_map(|(r, chain)| {
                            let newest = chain.into_iter().rev().find(|(vts, _)| vts.get() <= t)?;
                            Some((r.sequence, newest.1))
                        })
                        .collect();
                    for r in (0..42).map(spread) {
                        let got = root
                            .newest_at(r, ts(t))
                            .map(|(_, e)| e.map(|e| root.values(e)));
                        prop_assert_eq!(got, expected.get(&r).cloned(), "row {} at {}", r, t);
                    }
                }
                Ok(())
            };
            check_newest(&root, &d, last)?;
            if let Some((root, d, last)) = saved {
                check_newest(&root, &d, last)?;
            }
        }
    }

    /// Review of the bisect fix (2026-11-03): rows asked in any order are answered like the
    /// ascending order (the old row-set cursor assumed ascending ids), and the row set grows
    /// its tree at the top (2 slots per inner node and pages of 64 rows in tests) with one page
    /// per touched 64 rows.
    #[test]
    fn reads_in_any_order_and_row_set_growth() {
        let mut w = DeltaWriter::new(schema(), 0, 4, 3);
        let mut t = 6;
        // Pages 0, 2, 3, 6, ...: the tree grows from 1 to 2 (row 130) and 3 (row 398) levels.
        for r in [0u64, 130, 200, 398, 64, 2, 396] {
            w.append(id(r), ts(t), Some(&image(r)));
            t += 1;
        }
        let root = w.root();
        // Rows 0, 2, 64, 130, 200, 396, 398 touch pages 0, 1, 2, 3, 6.
        assert_eq!(root.rows.pages(), 5);
        assert_eq!(root.rows.height(), 3, "grown to the page of row 398");
        // Roots of heights 1, 2, 3; the level-1 node of pages 2–3; the path to page 6.
        assert_eq!(root.rows.inner_nodes(), 6);
        for r in 0..450 {
            assert_eq!(
                root.rows.contains(r),
                [0, 2, 64, 130, 200, 396, 398].contains(&r),
                "row {r}"
            );
        }
        let read = |r: u64| {
            root.newest_at(r, ts(t))
                .map(|(_, e)| root.values(e.expect("a put")))
        };
        let ascending: Vec<_> = [0u64, 2, 4, 64, 130, 200, 202, 396, 398]
            .into_iter()
            .map(|r| (r, read(r)))
            .collect();
        for (r, v) in &ascending {
            let held = [0, 2, 64, 130, 200, 396, 398].contains(r);
            assert_eq!(v.clone(), held.then(|| image(*r)), "row {r}");
        }
        let mut shuffled: Vec<_> = [398u64, 4, 200, 0, 396, 130, 2, 202, 64]
            .into_iter()
            .map(|r| (r, read(r)))
            .collect();
        shuffled.sort_by_key(|(r, _)| *r);
        assert_eq!(shuffled, ascending);
    }

    pub(super) fn image(n: u64) -> Vec<Value> {
        vec![
            Value::Int64(n as i64),
            Value::text(&format!("s{}", n % 5)),
            Value::float(0.5),
            Value::Bool(n.is_multiple_of(2)),
            Value::Json(Json::parse("[1]").unwrap()),
        ]
    }

    /// A root loaded before 100 appends, seals and run merges still answers as before.
    #[test]
    fn a_root_does_not_change_when_the_writer_moves_on() {
        let mut w = DeltaWriter::new(schema(), 7, 4, 3);
        let mut d = DeltaStore::new(&TYPES);
        for t in 6..20u64 {
            let values = (t % 3 != 0).then(|| image(t));
            w.append(id(t % 7), ts(t), values.as_deref());
            d.apply(id(t % 7), ts(t), values.as_deref());
        }
        let root = w.root();
        let before: Vec<_> = (5..21).map(|t| visible_at(&root, ts(t))).collect();
        for t in 20..120u64 {
            w.append(id(t % 13), ts(t), Some(&image(t * 3)));
            if let Some(m) = w.root().merge_runs(RunMergePolicy { fan_in: 2 }) {
                assert!(w.install_merged_run(m));
            }
        }
        assert!(w.seal_stats().seals > 30);
        assert!(w.root().run_tiers().iter().any(|t| *t > 1), "merged");
        for (t, expected) in (5..21).zip(&before) {
            let now = visible_at(&root, ts(t));
            assert_eq!(&now, expected, "at {t}");
            let oracle: Vec<_> = d
                .visible_at(ts(t))
                .into_iter()
                .map(|(r, v)| (r.sequence, v))
                .collect();
            assert_eq!(now, oracle);
        }
        assert_eq!(root.version_count(), 14);
        assert_eq!(root.generation, 7);
    }

    /// A merge installs only if its inputs are still present and the generation matches.
    #[test]
    fn stale_merges_are_refused() {
        let mut w = DeltaWriter::new(schema(), 1, 2, 1);
        for t in 6..10 {
            w.append(id(t), ts(t), None);
        }
        let policy = RunMergePolicy { fan_in: 2 };
        let first = w.root().merge_runs(policy).unwrap();
        let again = w.root().merge_runs(policy).unwrap();
        assert_eq!((first.inputs(), first.len(), first.tier()), (2, 2, 1));
        assert!(w.install_merged_run(first));
        assert!(!w.install_merged_run(again), "inputs replaced already");
        assert_eq!(w.root().run_tiers(), vec![1, 0, 0]);
        let mut other = DeltaWriter::new(schema(), 2, 2, 1);
        for t in 6..8 {
            other.append(id(t), ts(t), None);
        }
        let foreign = other.root().merge_runs(policy).unwrap();
        assert!(!w.install_merged_run(foreign), "another generation");
        assert_eq!(w.root().run_tiers(), vec![1, 0, 0]);
    }

    /// `entries_at_or_below` follows the timestamps, across chunk boundaries.
    #[test]
    fn entries_at_or_below_follow_the_timestamps() {
        let mut w = DeltaWriter::new(schema(), 0, 3, 8);
        // Row 1 at 6, 7, 9; row 2 at 7, 8; row 3 at 9.
        for (r, t) in [(1, 6), (1, 7), (2, 7), (2, 8), (1, 9), (3, 9)] {
            w.append(id(r), ts(t), None);
        }
        let root = w.root();
        let at = |t| root.entries_at_or_below(ts(t));
        assert_eq!(at(5), 0);
        assert_eq!(at(6), 1);
        assert_eq!(at(7), 3);
        assert_eq!(at(8), 4);
        assert_eq!(at(9), 6);
        assert_eq!(at(100), 6);
    }

    /// Strings are stored once per generation.
    #[test]
    fn strings_are_interned() {
        let mut w = DeltaWriter::new(schema(), 0, 2, 4);
        let text = |s: &str| {
            vec![
                Value::Null,
                Value::text(s),
                Value::Null,
                Value::Null,
                Value::Null,
            ]
        };
        for (t, s) in [(6, "a"), (7, "zz"), (8, "zz"), (9, "y"), (10, "a")] {
            w.append(id(t), ts(t), Some(&text(s)));
        }
        let root = w.root();
        assert_eq!(root.text_len, 3, "a, zz and y");
        assert_eq!(
            visible_at(&root, ts(10))
                .into_iter()
                .map(|(_, v)| v[1].clone())
                .collect::<Vec<_>>(),
            ["a", "zz", "zz", "y", "a"].map(Value::text)
        );
    }
}

/// Loom smoke model of the `crate::memtable::sync` shim (the full publication models drive these
/// types from `rizzdb-txn`).
#[cfg(all(test, loom))]
mod loom_tests {
    use std::sync::Arc;

    use loom::sync::Mutex;
    use rizzdb_core::{DataType, RowId, Timestamp, Value};

    use crate::memtable::{DeltaWriter, MemSchema};

    /// A two-entry commit (crossing a chunk boundary, sealed, with two strings) published
    /// through a mutex is seen whole or not at all, and never as an unset slot.
    #[test]
    fn loom_root_publishes_whole_commits() {
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(3);
        builder.check(|| {
            let schema = Arc::new(MemSchema::new(&[DataType::Int64, DataType::Text]));
            let mut writer = DeltaWriter::new(schema, 0, 1, 2);
            let cell = Arc::new(Mutex::new(writer.root()));
            let published = cell.clone();
            let thread = loom::thread::spawn(move || {
                for (row, text) in [(1, "x"), (2, "y")] {
                    let values = [Value::Int64(row as i64), Value::text(text)];
                    writer.append(RowId::new(row), Timestamp::new(2), Some(&values));
                }
                *published.lock().unwrap() = writer.root();
            });
            let root = cell.lock().unwrap().clone();
            let rows: Vec<_> = root
                .cursor(None)
                .map(|(row, _, e)| (row, root.values(e.expect("puts only"))))
                .collect();
            assert!(rows.is_empty() || rows.len() == 2, "{rows:?}");
            for (row, values) in rows {
                let text = if row == 1 { "x" } else { "y" };
                assert_eq!(values, [Value::Int64(row as i64), Value::text(text)]);
            }
            thread.join().unwrap();
        });
    }

    /// `RowSet` publication: the writer appends row 1, publishes root R, then appends rows 2
    /// (row 1's page) and 130 (a new page and, under loom, a new root that grows the tree by a
    /// level) after the publication. A reader takes a root from the mutex while the writer may
    /// still be appending and reads rows 1, 2 and 130 (out of order too) via `newest_at`: the
    /// empty root holds none of them; R holds row 1's value and no entry of rows 2 and 130,
    /// even when it sees the bits, pages and nodes the writer set after it.
    #[test]
    fn loom_reads_see_the_row_set_of_their_root() {
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(3);
        builder.check(|| {
            let schema = Arc::new(MemSchema::new(&[DataType::Int64]));
            let id = |n| RowId::new(n);
            let mut writer = DeltaWriter::new(schema, 0, 1, 1);
            let cell = Arc::new(Mutex::new(writer.root()));
            let published = cell.clone();
            let thread = loom::thread::spawn(move || {
                writer.append(id(1), Timestamp::new(2), Some(&[Value::Int64(1)]));
                *published.lock().unwrap() = writer.root();
                // Appends after the publication, which no published root covers.
                writer.append(id(2), Timestamp::new(3), Some(&[Value::Int64(2)]));
                writer.append(id(130), Timestamp::new(3), Some(&[Value::Int64(130)]));
            });
            let root = cell.lock().unwrap().clone();
            let first = (root.version_count() > 0).then(|| vec![Value::Int64(1)]);
            for order in [[1u64, 2, 130], [130, 1, 2]] {
                for row in order {
                    let got = root
                        .newest_at(row, Timestamp::new(3))
                        .map(|(_, e)| root.values(e.expect("a put")));
                    let expected = if row == 1 { first.clone() } else { None };
                    assert_eq!(
                        got,
                        expected,
                        "row {row} from a root of {} entries",
                        root.version_count()
                    );
                }
            }
            thread.join().unwrap();
        });
    }
}
