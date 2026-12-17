//! Dynamic JSON path roaring-bitmap index (`ADR-0049`).
//!
//! Maps `(dot_path, typed_scalar_value)` pairs flattened from a `DataType::Json` column to
//! [`RoaringBitmap`] document sets (`u32` row sequences). Path and per-path value cardinalities
//! are bounded by [`MAX_JSON_BITMAP_PATHS`] and [`MAX_JSON_BITMAP_VALUES_PER_PATH`]; rows whose
//! paths or values exceed those caps are recorded in overflow bitmaps so callers can recheck
//! them against row storage with zero false negatives (`ADR-0008` superset discipline).

use std::collections::BTreeMap;
use std::ops::Bound;
use std::sync::Arc;

use rizzdb_core::{
    Column, ColumnVec, DataType, Error, F64, Json, JsonScalarRef, MAX_JSON_FLATTEN_DEPTH, Result,
    Value, ValueRange, coerce_shredded_scalar,
};
use roaring::RoaringBitmap;

/// Maximum distinct JSON dot-paths tracked in a single [`JsonBitmapIndex`].
pub const MAX_JSON_BITMAP_PATHS: usize = 256;

/// Maximum distinct typed scalar values tracked per JSON dot-path.
pub const MAX_JSON_BITMAP_VALUES_PER_PATH: usize = 65_536;

/// Maximum UTF-8 byte length of a single indexed JSON dot-path.
pub const MAX_JSON_BITMAP_PATH_LEN: usize = 256;

/// Maximum UTF-8 byte length of a single indexed JSON `Text` scalar value; longer strings spill
/// that document into the path's `overflow_docs` bitmap so row storage is rechecked with zero
/// false negatives (`ADR-0008`).
pub const MAX_JSON_BITMAP_TEXT_LEN: usize = 1_024;

/// Default maximum approximate heap memory footprint (bytes) of a single [`JsonBitmapIndex`].
/// When exceeded, the largest path's value map is spilled to its `overflow_docs` bitmap so RAM
/// and `.jbm` sidecar size stay strictly bounded while preserving exact query semantics.
pub const DEFAULT_MAX_JSON_BITMAP_BYTES: usize = 32 * 1024 * 1024;

/// 8-byte header magic (`RZJBM\0\0` + version byte `1`; ADR-0049, ADR-0053).
const MAGIC_V1: &[u8; 8] = b"RZJBM\0\0\x01";

const TYPE_BOOL: u8 = 1 << 0;
const TYPE_INT64: u8 = 1 << 1;
const TYPE_FLOAT64: u8 = 1 << 2;
const TYPE_TEXT: u8 = 1 << 3;

/// Summary statistics for a live [`JsonBitmapIndex`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct JsonBitmapStats {
    /// Number of indexed live documents.
    pub doc_count: u64,
    /// Number of distinct tracked JSON dot-paths.
    pub path_count: usize,
    /// Total number of distinct `(path, value)` posting bitmaps.
    pub value_count: usize,
    /// Approximate heap memory footprint in bytes.
    pub memory_bytes: usize,
}

#[inline]
fn value_key_bytes(val: &Value) -> usize {
    std::mem::size_of::<Value>()
        + match val {
            Value::Text(s) => s.len(),
            _ => 0,
        }
}

#[derive(Clone, Debug, Default)]
struct PathBitmap {
    values: BTreeMap<Value, RoaringBitmap>,
    overflow_docs: RoaringBitmap,
    type_mask: u8,
    /// Set once `values` was spilled to `overflow_docs` to enforce `max_bytes`; subsequent
    /// inserts for this path go directly to `overflow_docs` instead of thrashing.
    budget_spilled: bool,
}

impl PathBitmap {
    fn insert(&mut self, val: Value, doc_id: u32) -> usize {
        if self.budget_spilled {
            self.overflow_docs.insert(doc_id);
            return 2;
        }
        let added = value_key_bytes(&val) + 64;
        self.type_mask |= scalar_type_bit(&val);
        self.values.entry(val).or_default().insert(doc_id);
        added
    }

    fn merge_bitmap(&mut self, val: Value, bm: RoaringBitmap, max_values_per_path: usize) -> usize {
        if bm.is_empty() {
            return 0;
        }
        if self.budget_spilled
            || matches!(&val, Value::Text(s) if s.len() > MAX_JSON_BITMAP_TEXT_LEN)
        {
            let delta = bm.serialized_size();
            self.overflow_docs |= bm;
            return delta;
        }
        if let Some(existing) = self.values.get_mut(&val) {
            let delta = bm.serialized_size();
            *existing |= bm;
            delta
        } else if self.values.len() < max_values_per_path {
            let delta = value_key_bytes(&val) + bm.serialized_size() + 64;
            self.type_mask |= scalar_type_bit(&val);
            self.values.insert(val, bm);
            delta
        } else {
            let delta = bm.serialized_size();
            self.overflow_docs |= bm;
            delta
        }
    }

    fn values_bytes(&self) -> usize {
        let mut total = 0usize;
        for (val, bm) in &self.values {
            total = total.saturating_add(value_key_bytes(val) + bm.serialized_size());
        }
        total
    }

    fn spill_values_to_overflow(&mut self) {
        for (_, bm) in std::mem::take(&mut self.values) {
            self.overflow_docs |= bm;
        }
        self.type_mask = 0;
        self.budget_spilled = true;
    }

    fn remove_doc(&mut self, doc_id: u32) {
        self.overflow_docs.remove(doc_id);
        let mut emptied: Option<Value> = None;
        for (val, bm) in &mut self.values {
            if bm.remove(doc_id) {
                if bm.is_empty() {
                    emptied = Some(val.clone());
                }
                break;
            }
        }
        if let Some(val) = emptied {
            self.values.remove(&val);
            self.type_mask = self
                .values
                .keys()
                .fold(0u8, |mask, v| mask | scalar_type_bit(v));
        }
        if self.is_empty() {
            self.budget_spilled = false;
        }
    }

    fn is_empty(&self) -> bool {
        self.values.is_empty() && self.overflow_docs.is_empty()
    }
}

fn scalar_type_bit(v: &Value) -> u8 {
    match v {
        Value::Bool(_) => TYPE_BOOL,
        Value::Int64(_) => TYPE_INT64,
        Value::Float64(_) => TYPE_FLOAT64,
        Value::Text(_) => TYPE_TEXT,
        _ => 0,
    }
}

fn normalize_path(path: &str) -> &str {
    path.strip_prefix("$.").unwrap_or(path)
}

fn value_in_range(val: &Value, lower: &Bound<Value>, upper: &Bound<Value>) -> bool {
    let lo_ok = match lower {
        Bound::Unbounded => true,
        Bound::Included(l) => val >= l,
        Bound::Excluded(l) => val > l,
    };
    if !lo_ok {
        return false;
    }
    match upper {
        Bound::Unbounded => true,
        Bound::Included(u) => val <= u,
        Bound::Excluded(u) => val < u,
    }
}

/// One pre-flattened JSON index event computed during commit preparation outside the global
/// commit lock.
#[derive(Clone, Debug)]
pub enum PreparedJsonEvent {
    /// Indexable scalar `(dot_path, value)` passing path/text length caps.
    Scalar(String, Value),
    /// Path that exceeded per-path value/array caps or text length cap.
    OverflowPath(String),
    /// Document exceeded flatten depth or path length cap.
    OverflowAny,
}

/// Pre-flattened JSON document delta ready to install into [`JsonBitmapIndex`] without parsing
/// JSON under the global commit lock.
#[derive(Clone, Debug, Default)]
pub struct PreparedJsonDoc {
    /// Flattened events extracted from the JSON column (empty for SQL `NULL`).
    pub events: Vec<PreparedJsonEvent>,
    /// Approximate heap bytes occupied by this prepared document.
    pub approx_bytes: usize,
}

impl PreparedJsonDoc {
    /// Flattens an optional `Json` value into a [`PreparedJsonDoc`].
    pub fn from_json(json: Option<&Json>) -> Self {
        let Some(j) = json else {
            return Self::default();
        };
        let mut events = Vec::new();
        let mut approx_bytes = 64usize;
        let mut saw_overflow_any = false;
        let _ = rizzdb_core::json_for_each_indexable(j, MAX_JSON_FLATTEN_DEPTH, |ev| match ev {
            rizzdb_core::JsonIndexEvent::Scalar(path, sv) => {
                if path.is_empty() || path.len() > MAX_JSON_BITMAP_PATH_LEN {
                    if !saw_overflow_any {
                        saw_overflow_any = true;
                        events.push(PreparedJsonEvent::OverflowAny);
                    }
                    return;
                }
                if matches!(sv, JsonScalarRef::Text(s) if s.len() > MAX_JSON_BITMAP_TEXT_LEN) {
                    approx_bytes = approx_bytes.saturating_add(32 + path.len());
                    events.push(PreparedJsonEvent::OverflowPath(path.to_owned()));
                    return;
                }
                let val = sv.to_value();
                approx_bytes = approx_bytes.saturating_add(48 + path.len() + value_key_bytes(&val));
                events.push(PreparedJsonEvent::Scalar(path.to_owned(), val));
            }
            rizzdb_core::JsonIndexEvent::OverflowPath(path) => {
                if path.is_empty() || path.len() > MAX_JSON_BITMAP_PATH_LEN {
                    if !saw_overflow_any {
                        saw_overflow_any = true;
                        events.push(PreparedJsonEvent::OverflowAny);
                    }
                    return;
                }
                approx_bytes = approx_bytes.saturating_add(32 + path.len());
                events.push(PreparedJsonEvent::OverflowPath(path.to_owned()));
            }
            rizzdb_core::JsonIndexEvent::OverflowAny => {
                if !saw_overflow_any {
                    saw_overflow_any = true;
                    events.push(PreparedJsonEvent::OverflowAny);
                }
            }
        });
        Self {
            events,
            approx_bytes,
        }
    }
}

/// In-memory dynamic JSON path roaring-bitmap index (`ADR-0049`).
#[derive(Clone, Debug)]
pub struct JsonBitmapIndex {
    paths: BTreeMap<String, PathBitmap>,
    overflow_path_docs: RoaringBitmap,
    live_docs: RoaringBitmap,
    max_bytes: usize,
    approx_bytes: usize,
}

impl Default for JsonBitmapIndex {
    fn default() -> Self {
        Self {
            paths: BTreeMap::new(),
            overflow_path_docs: RoaringBitmap::new(),
            live_docs: RoaringBitmap::new(),
            max_bytes: DEFAULT_MAX_JSON_BITMAP_BYTES,
            approx_bytes: 0,
        }
    }
}

impl JsonBitmapIndex {
    /// Creates an empty index with the default heap budget ([`DEFAULT_MAX_JSON_BITMAP_BYTES`]).
    pub fn new() -> Self {
        Self::default()
    }

    /// Configures the maximum approximate heap memory footprint in bytes.
    pub fn with_max_bytes(mut self, max_bytes: usize) -> Self {
        self.set_max_bytes(max_bytes);
        self
    }

    /// Updates the maximum approximate heap memory footprint in bytes, immediately spilling
    /// excess paths to overflow bitmaps if the index currently exceeds `max_bytes`.
    pub fn set_max_bytes(&mut self, max_bytes: usize) {
        self.max_bytes = max_bytes.max(1024);
        self.enforce_budget();
    }

    /// Configured maximum approximate heap memory footprint in bytes.
    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    #[inline]
    fn account_bytes(&mut self, delta: usize) {
        self.approx_bytes = self.approx_bytes.saturating_add(delta);
        if self.approx_bytes > self.max_bytes {
            self.enforce_budget();
        }
    }

    /// Spills the largest path value maps to `overflow_docs` (and, if all value maps are already
    /// empty, folds the largest path's `overflow_docs` into `overflow_path_docs`) until the exact
    /// heap footprint fits within `self.max_bytes`.
    fn enforce_budget(&mut self) {
        let mut total = self.stats().memory_bytes;
        while total > self.max_bytes {
            let largest_values_path = self
                .paths
                .iter()
                .filter(|(_, pb)| !pb.values.is_empty())
                .max_by_key(|(_, pb)| pb.values_bytes())
                .map(|(p, _)| p.clone());
            if let Some(path) = largest_values_path {
                if let Some(pb) = self.paths.get_mut(&path) {
                    pb.spill_values_to_overflow();
                }
                total = self.stats().memory_bytes;
                continue;
            }
            let largest_overflow_path = self
                .paths
                .iter()
                .max_by_key(|(p, pb)| p.capacity() + pb.overflow_docs.serialized_size())
                .map(|(p, _)| p.clone());
            let Some(path) = largest_overflow_path else {
                break;
            };
            if let Some(pb) = self.paths.remove(&path) {
                self.overflow_path_docs |= pb.overflow_docs;
            }
            total = self.stats().memory_bytes;
        }
        self.approx_bytes = total;
    }

    /// All currently indexed live document IDs (row sequences).
    pub fn live_docs(&self) -> &RoaringBitmap {
        &self.live_docs
    }

    /// Number of indexed live documents.
    pub fn doc_count(&self) -> u64 {
        self.live_docs.len()
    }

    /// Summary statistics for diagnostics and memory reporting.
    pub fn stats(&self) -> JsonBitmapStats {
        let mut value_count = 0usize;
        let mut memory_bytes =
            self.live_docs.serialized_size() + self.overflow_path_docs.serialized_size();
        for (path, pb) in &self.paths {
            memory_bytes += path.capacity() + pb.overflow_docs.serialized_size();
            value_count += pb.values.len();
            for (val, bm) in &pb.values {
                memory_bytes += value_key_bytes(val) + bm.serialized_size();
            }
        }
        JsonBitmapStats {
            doc_count: self.live_docs.len(),
            path_count: self.paths.len(),
            value_count,
            memory_bytes,
        }
    }

    /// Removes `doc_id` from all posting bitmaps and live tracking.
    pub fn remove_doc(&mut self, doc_id: u32) {
        if !self.live_docs.remove(doc_id) {
            return;
        }
        self.overflow_path_docs.remove(doc_id);
        self.paths.retain(|_, pb| {
            pb.remove_doc(doc_id);
            !pb.is_empty()
        });
    }

    /// Indexes a document from its optional `Json` column value (`None` for SQL `NULL`).
    pub fn insert_doc_json(&mut self, doc_id: u32, json: Option<&Json>) {
        if self.live_docs.contains(doc_id) {
            self.remove_doc(doc_id);
        }
        self.live_docs.insert(doc_id);
        let Some(j) = json else {
            return;
        };
        let _ = rizzdb_core::json_for_each_indexable(j, MAX_JSON_FLATTEN_DEPTH, |ev| match ev {
            rizzdb_core::JsonIndexEvent::Scalar(path, sv) => {
                self.insert_scalar_ref(
                    doc_id,
                    path,
                    sv,
                    MAX_JSON_BITMAP_PATHS,
                    MAX_JSON_BITMAP_VALUES_PER_PATH,
                );
            }
            rizzdb_core::JsonIndexEvent::OverflowPath(path) => {
                self.mark_path_overflow(doc_id, path, MAX_JSON_BITMAP_PATHS);
            }
            rizzdb_core::JsonIndexEvent::OverflowAny => {
                self.overflow_path_docs.insert(doc_id);
            }
        });
    }

    /// Installs a pre-flattened [`PreparedJsonDoc`] (built during commit preparation outside the
    /// global commit lock) for `doc_id`.
    pub fn insert_prepared_doc(&mut self, doc_id: u32, doc: PreparedJsonDoc) {
        if self.live_docs.contains(doc_id) {
            self.remove_doc(doc_id);
        }
        self.live_docs.insert(doc_id);
        for ev in doc.events {
            match ev {
                PreparedJsonEvent::Scalar(path, val) => {
                    self.insert_owned_scalar(
                        doc_id,
                        path,
                        val,
                        MAX_JSON_BITMAP_PATHS,
                        MAX_JSON_BITMAP_VALUES_PER_PATH,
                    );
                }
                PreparedJsonEvent::OverflowPath(path) => {
                    self.mark_path_overflow(doc_id, &path, MAX_JSON_BITMAP_PATHS);
                }
                PreparedJsonEvent::OverflowAny => {
                    self.overflow_path_docs.insert(doc_id);
                }
            }
        }
    }

    /// Marks a batch of unique snapshot `doc_ids` as live in bulk (monotonic `push` fast path).
    ///
    /// Intended for single-pass bulk index builds over clean snapshot chunks; caller guarantees
    /// each `doc_id` is unique across the build.
    pub fn add_live_docs(&mut self, doc_ids: &[u32]) {
        for &doc_id in doc_ids {
            if !self.live_docs.push(doc_id) {
                self.live_docs.insert(doc_id);
            }
        }
    }

    /// Indexes scalar fields from a residual [`Json`] document for an already-live `doc_id`
    /// during a bulk build over shredded chunks (`ADR-0049`).
    pub fn insert_residual_json(&mut self, doc_id: u32, json: &Json) {
        let _ = rizzdb_core::json_for_each_indexable(json, MAX_JSON_FLATTEN_DEPTH, |ev| match ev {
            rizzdb_core::JsonIndexEvent::Scalar(path, sv) => {
                self.insert_scalar_ref(
                    doc_id,
                    path,
                    sv,
                    MAX_JSON_BITMAP_PATHS,
                    MAX_JSON_BITMAP_VALUES_PER_PATH,
                );
            }
            rizzdb_core::JsonIndexEvent::OverflowPath(path) => {
                self.mark_path_overflow(doc_id, path, MAX_JSON_BITMAP_PATHS);
            }
            rizzdb_core::JsonIndexEvent::OverflowAny => {
                self.overflow_path_docs.insert(doc_id);
            }
        });
    }

    /// Merges a disjoint-document shard `other` into `self` (for parallel bulk index builds).
    ///
    /// Exact under path/value cardinality caps; any paths or values exceeding the caps are folded
    /// into overflow bitmaps so callers retain zero false negatives (`ADR-0008`).
    pub fn merge_disjoint(&mut self, other: Self) {
        self.live_docs |= other.live_docs;
        self.overflow_path_docs |= other.overflow_path_docs;
        for (path, other_pb) in other.paths {
            let mut delta = 0usize;
            if self.paths.contains_key(&path) || self.paths.len() < MAX_JSON_BITMAP_PATHS {
                let dst = self.paths.entry(path).or_default();
                dst.overflow_docs |= other_pb.overflow_docs;
                if other_pb.budget_spilled {
                    dst.spill_values_to_overflow();
                }
                for (val, bm) in other_pb.values {
                    delta = delta.saturating_add(dst.merge_bitmap(
                        val,
                        bm,
                        MAX_JSON_BITMAP_VALUES_PER_PATH,
                    ));
                }
            } else {
                self.overflow_path_docs |= other_pb.overflow_docs;
                for (_, bm) in other_pb.values {
                    self.overflow_path_docs |= bm;
                }
            }
            if delta > 0 {
                self.account_bytes(delta);
            }
        }
        self.enforce_budget();
    }

    /// Bulk-indexes one decoded shredded subcolumn (`path`, `col`) aligned 1:1 with unique
    /// snapshot `doc_ids` (already marked live via [`Self::add_live_docs`]) without reconstructing
    /// or re-parsing JSON strings (`ADR-0049`).
    pub fn insert_shredded_column(&mut self, path: &str, col: &Column, doc_ids: &[u32]) {
        let validity = col.validity();
        debug_assert_eq!(validity.len(), doc_ids.len());
        if doc_ids.is_empty() || !validity.iter().any(|&v| v) {
            return;
        }
        // Record every ancestor object path (`"a"`, `"a.b"` for `"a.b.c"`) in that ancestor's
        // per-path overflow bitmap so queries on parent object paths recheck storage instead of
        // producing false negatives (`ADR-0049`).
        for (dot_pos, _) in path.match_indices('.') {
            let parent = &path[..dot_pos];
            if parent.is_empty()
                || parent.len() > MAX_JSON_BITMAP_PATH_LEN
                || (!self.paths.contains_key(parent) && self.paths.len() >= MAX_JSON_BITMAP_PATHS)
            {
                for (&doc_id, &valid) in doc_ids.iter().zip(validity.iter()) {
                    if valid && !self.overflow_path_docs.push(doc_id) {
                        self.overflow_path_docs.insert(doc_id);
                    }
                }
            } else {
                let pb = if let Some(pb) = self.paths.get_mut(parent) {
                    pb
                } else {
                    self.paths.entry(parent.to_owned()).or_default()
                };
                for (&doc_id, &valid) in doc_ids.iter().zip(validity.iter()) {
                    if valid && !pb.overflow_docs.push(doc_id) {
                        pb.overflow_docs.insert(doc_id);
                    }
                }
            }
        }
        if path.is_empty()
            || path.len() > MAX_JSON_BITMAP_PATH_LEN
            || (!self.paths.contains_key(path) && self.paths.len() >= MAX_JSON_BITMAP_PATHS)
        {
            for (&doc_id, &valid) in doc_ids.iter().zip(validity.iter()) {
                if valid && !self.overflow_path_docs.push(doc_id) {
                    self.overflow_path_docs.insert(doc_id);
                }
            }
            return;
        }

        let mut bulk_delta = 0usize;
        match col.data() {
            ColumnVec::Dict(d) => {
                let n_codes = d.code_count();
                let pb = self.paths.entry(path.to_owned()).or_default();
                if pb.budget_spilled {
                    for (&valid, &doc_id) in validity.iter().zip(doc_ids.iter()) {
                        if valid && !pb.overflow_docs.push(doc_id) {
                            pb.overflow_docs.insert(doc_id);
                        }
                    }
                    bulk_delta = doc_ids.len() * 2;
                } else if pb.values.len().saturating_add(n_codes) <= MAX_JSON_BITMAP_VALUES_PER_PATH
                {
                    let mut per_code: Vec<RoaringBitmap> = vec![RoaringBitmap::new(); n_codes];
                    for ((&code, &valid), &doc_id) in
                        d.codes.iter().zip(validity.iter()).zip(doc_ids.iter())
                    {
                        if valid {
                            let bm = &mut per_code[code as usize];
                            if !bm.push(doc_id) {
                                bm.insert(doc_id);
                            }
                        }
                    }
                    for (code, bm) in per_code.into_iter().enumerate() {
                        if !bm.is_empty() {
                            let val = Value::Text(Arc::clone(d.string(code as u32)));
                            bulk_delta = bulk_delta.saturating_add(pb.merge_bitmap(
                                val,
                                bm,
                                MAX_JSON_BITMAP_VALUES_PER_PATH,
                            ));
                        }
                    }
                } else {
                    for ((&code, &valid), &doc_id) in
                        d.codes.iter().zip(validity.iter()).zip(doc_ids.iter())
                    {
                        if valid {
                            let s = d.string(code);
                            self.insert_scalar_ref(
                                doc_id,
                                path,
                                JsonScalarRef::Text(s.as_ref()),
                                MAX_JSON_BITMAP_PATHS,
                                MAX_JSON_BITMAP_VALUES_PER_PATH,
                            );
                        }
                    }
                }
            }
            ColumnVec::Bool(v) => {
                let mut t_bm = RoaringBitmap::new();
                let mut f_bm = RoaringBitmap::new();
                for ((&b, &valid), &doc_id) in v.iter().zip(validity.iter()).zip(doc_ids.iter()) {
                    if valid {
                        let bm = if b { &mut t_bm } else { &mut f_bm };
                        if !bm.push(doc_id) {
                            bm.insert(doc_id);
                        }
                    }
                }
                let pb = self.paths.entry(path.to_owned()).or_default();
                bulk_delta = bulk_delta.saturating_add(pb.merge_bitmap(
                    Value::Bool(true),
                    t_bm,
                    MAX_JSON_BITMAP_VALUES_PER_PATH,
                ));
                bulk_delta = bulk_delta.saturating_add(pb.merge_bitmap(
                    Value::Bool(false),
                    f_bm,
                    MAX_JSON_BITMAP_VALUES_PER_PATH,
                ));
            }
            ColumnVec::Int64(v) => {
                let existing_len = self.paths.get(path).map_or(0, |pb| pb.values.len());
                let mut local: BTreeMap<i64, RoaringBitmap> = BTreeMap::new();
                let mut may_overflow = false;
                for ((&n, &valid), &doc_id) in v.iter().zip(validity.iter()).zip(doc_ids.iter()) {
                    if valid {
                        if !local.contains_key(&n)
                            && existing_len + local.len() >= MAX_JSON_BITMAP_VALUES_PER_PATH
                        {
                            may_overflow = true;
                            break;
                        }
                        let bm = local.entry(n).or_default();
                        if !bm.push(doc_id) {
                            bm.insert(doc_id);
                        }
                    }
                }
                if !may_overflow {
                    let pb = self.paths.entry(path.to_owned()).or_default();
                    for (n, bm) in local {
                        bulk_delta = bulk_delta.saturating_add(pb.merge_bitmap(
                            Value::Int64(n),
                            bm,
                            MAX_JSON_BITMAP_VALUES_PER_PATH,
                        ));
                    }
                } else {
                    for ((&n, &valid), &doc_id) in v.iter().zip(validity.iter()).zip(doc_ids.iter())
                    {
                        if valid {
                            self.insert_scalar_ref(
                                doc_id,
                                path,
                                JsonScalarRef::Int64(n),
                                MAX_JSON_BITMAP_PATHS,
                                MAX_JSON_BITMAP_VALUES_PER_PATH,
                            );
                        }
                    }
                }
            }
            ColumnVec::Float64(v) => {
                let existing_len = self.paths.get(path).map_or(0, |pb| pb.values.len());
                let mut local: BTreeMap<F64, RoaringBitmap> = BTreeMap::new();
                let mut may_overflow = false;
                for ((&f, &valid), &doc_id) in v.iter().zip(validity.iter()).zip(doc_ids.iter()) {
                    if valid {
                        let raw = f.get();
                        if !raw.is_finite() || raw.to_bits() == (-0.0_f64).to_bits() {
                            continue;
                        }
                        if !local.contains_key(&f)
                            && existing_len + local.len() >= MAX_JSON_BITMAP_VALUES_PER_PATH
                        {
                            may_overflow = true;
                            break;
                        }
                        let bm = local.entry(f).or_default();
                        if !bm.push(doc_id) {
                            bm.insert(doc_id);
                        }
                    }
                }
                if !may_overflow {
                    let pb = self.paths.entry(path.to_owned()).or_default();
                    for (f, bm) in local {
                        bulk_delta = bulk_delta.saturating_add(pb.merge_bitmap(
                            Value::Float64(f),
                            bm,
                            MAX_JSON_BITMAP_VALUES_PER_PATH,
                        ));
                    }
                } else {
                    for ((&f, &valid), &doc_id) in v.iter().zip(validity.iter()).zip(doc_ids.iter())
                    {
                        if valid {
                            let raw = f.get();
                            if raw.is_finite() && raw.to_bits() != (-0.0_f64).to_bits() {
                                self.insert_scalar_ref(
                                    doc_id,
                                    path,
                                    JsonScalarRef::Float64(raw),
                                    MAX_JSON_BITMAP_PATHS,
                                    MAX_JSON_BITMAP_VALUES_PER_PATH,
                                );
                            }
                        }
                    }
                }
            }
            ColumnVec::Text(v) => {
                for ((s, &valid), &doc_id) in v.iter().zip(validity.iter()).zip(doc_ids.iter()) {
                    if valid {
                        self.insert_scalar_ref(
                            doc_id,
                            path,
                            JsonScalarRef::Text(s.as_ref()),
                            MAX_JSON_BITMAP_PATHS,
                            MAX_JSON_BITMAP_VALUES_PER_PATH,
                        );
                    }
                }
            }
            _ => {}
        }
        if bulk_delta > 0 {
            self.account_bytes(bulk_delta);
        }
    }

    fn mark_path_overflow(&mut self, doc_id: u32, path: &str, max_paths: usize) {
        if path.is_empty()
            || path.len() > MAX_JSON_BITMAP_PATH_LEN
            || (!self.paths.contains_key(path) && self.paths.len() >= max_paths)
        {
            self.overflow_path_docs.insert(doc_id);
            return;
        }
        let pb = if let Some(pb) = self.paths.get_mut(path) {
            pb
        } else {
            self.paths.entry(path.to_owned()).or_default()
        };
        pb.overflow_docs.insert(doc_id);
        self.account_bytes(2);
    }

    fn insert_scalar_ref(
        &mut self,
        doc_id: u32,
        path: &str,
        val: JsonScalarRef<'_>,
        max_paths: usize,
        max_values_per_path: usize,
    ) {
        if path.is_empty()
            || path.len() > MAX_JSON_BITMAP_PATH_LEN
            || (!self.paths.contains_key(path) && self.paths.len() >= max_paths)
        {
            self.overflow_path_docs.insert(doc_id);
            return;
        }
        if matches!(val, JsonScalarRef::Text(s) if s.len() > MAX_JSON_BITMAP_TEXT_LEN) {
            self.mark_path_overflow(doc_id, path, max_paths);
            return;
        }
        let pb = if let Some(pb) = self.paths.get_mut(path) {
            pb
        } else {
            self.paths.entry(path.to_owned()).or_default()
        };
        if pb.budget_spilled {
            pb.overflow_docs.insert(doc_id);
            self.account_bytes(2);
            return;
        }
        let found = match val {
            JsonScalarRef::Bool(b) => pb.values.get_mut(&Value::Bool(b)),
            JsonScalarRef::Int64(n) => pb.values.get_mut(&Value::Int64(n)),
            JsonScalarRef::Float64(f) => pb.values.get_mut(&Value::float(f)),
            JsonScalarRef::Text(s) if pb.values.len() <= 64 => {
                pb.values.iter_mut().find_map(|(k, bm)| match k {
                    Value::Text(ks) if ks.as_ref() == s => Some(bm),
                    _ => None,
                })
            }
            JsonScalarRef::Text(s) => pb.values.get_mut(&Value::text(s)),
        };
        let delta = if let Some(bm) = found {
            if bm.insert(doc_id) { 2 } else { 0 }
        } else if pb.values.len() < max_values_per_path {
            pb.insert(val.to_value(), doc_id)
        } else {
            pb.overflow_docs.insert(doc_id);
            2
        };
        if delta > 0 {
            self.account_bytes(delta);
        }
    }

    fn insert_owned_scalar(
        &mut self,
        doc_id: u32,
        path: String,
        val: Value,
        max_paths: usize,
        max_values_per_path: usize,
    ) {
        if path.is_empty()
            || path.len() > MAX_JSON_BITMAP_PATH_LEN
            || (!self.paths.contains_key(&path) && self.paths.len() >= max_paths)
        {
            self.overflow_path_docs.insert(doc_id);
            return;
        }
        let pb = self.paths.entry(path).or_default();
        if pb.budget_spilled {
            pb.overflow_docs.insert(doc_id);
            self.account_bytes(2);
            return;
        }
        let delta = if let Some(bm) = pb.values.get_mut(&val) {
            if bm.insert(doc_id) { 2 } else { 0 }
        } else if pb.values.len() < max_values_per_path {
            pb.insert(val, doc_id)
        } else {
            pb.overflow_docs.insert(doc_id);
            2
        };
        if delta > 0 {
            self.account_bytes(delta);
        }
    }

    /// Indexes a document from pre-flattened `(dot_path, scalar_value)` pairs.
    pub fn insert_doc_pairs(&mut self, doc_id: u32, pairs: Vec<(String, Value)>) {
        self.insert_doc_pairs_with_caps(
            doc_id,
            pairs,
            MAX_JSON_BITMAP_PATHS,
            MAX_JSON_BITMAP_VALUES_PER_PATH,
        );
    }

    /// Indexes a document with explicit path/value cardinality caps (exposed for tests).
    pub fn insert_doc_pairs_with_caps(
        &mut self,
        doc_id: u32,
        pairs: Vec<(String, Value)>,
        max_paths: usize,
        max_values_per_path: usize,
    ) {
        if self.live_docs.contains(doc_id) {
            self.remove_doc(doc_id);
        }
        self.live_docs.insert(doc_id);
        for (path, val) in pairs {
            if scalar_type_bit(&val) == 0 {
                continue;
            }
            if path.is_empty()
                || path.len() > MAX_JSON_BITMAP_PATH_LEN
                || (!self.paths.contains_key(&path) && self.paths.len() >= max_paths)
            {
                self.overflow_path_docs.insert(doc_id);
                continue;
            }
            if matches!(&val, Value::Text(s) if s.len() > MAX_JSON_BITMAP_TEXT_LEN) {
                self.mark_path_overflow(doc_id, &path, max_paths);
                continue;
            }
            let pb = if let Some(pb) = self.paths.get_mut(&path) {
                pb
            } else {
                self.paths.entry(path).or_default()
            };
            let delta = if pb.budget_spilled {
                pb.overflow_docs.insert(doc_id);
                2
            } else if let Some(bm) = pb.values.get_mut(&val) {
                if bm.insert(doc_id) { 2 } else { 0 }
            } else if pb.values.len() < max_values_per_path {
                pb.insert(val, doc_id)
            } else {
                pb.overflow_docs.insert(doc_id);
                2
            };
            if delta > 0 {
                self.account_bytes(delta);
            }
        }
    }

    /// Returns `(exact_hits, uncertain_overflow_docs)` for documents where `path` equals any value
    /// in `values`.
    ///
    /// `uncertain_overflow_docs` is empty unless cardinality caps were exceeded, in which case the
    /// caller must recheck those rows against storage to guarantee zero false negatives.
    pub fn match_values(&self, path: &str, values: &[Value]) -> (RoaringBitmap, RoaringBitmap) {
        let path = normalize_path(path);
        let mut hits = RoaringBitmap::new();
        let mut uncertain = self.overflow_path_docs.clone();
        let Some(pb) = self.paths.get(path) else {
            return (hits, uncertain);
        };
        uncertain |= &pb.overflow_docs;
        if values.is_empty() {
            return (hits, uncertain);
        }
        for v in values {
            if let Some(bm) = pb.values.get(v) {
                hits |= bm;
            }
            match v {
                Value::Float64(f) if (pb.type_mask & TYPE_INT64) != 0 => {
                    if let Some((lo, hi)) = rizzdb_core::f64_rounding_i64_range(*f) {
                        if lo == hi {
                            if rizzdb_core::i64_rounds_to_f64(lo, *f)
                                && let Some(bm) = pb.values.get(&Value::Int64(lo))
                            {
                                hits |= bm;
                            }
                        } else {
                            for (k, bm) in pb.values.range(Value::Int64(lo)..=Value::Int64(hi)) {
                                if let Value::Int64(iv) = k
                                    && rizzdb_core::i64_rounds_to_f64(*iv, *f)
                                {
                                    hits |= bm;
                                }
                            }
                        }
                    }
                }
                Value::Text(_) if (pb.type_mask & !TYPE_TEXT) != 0 => {
                    for (k, bm) in &pb.values {
                        if !matches!(k, Value::Text(_))
                            && coerce_shredded_scalar(k, DataType::Text) == *v
                        {
                            hits |= bm;
                        }
                    }
                }
                _ => {}
            }
        }
        (hits, uncertain)
    }

    /// Returns `(exact_hits, uncertain_overflow_docs)` for documents where `path`, interpreted as
    /// `target_type`, falls within `range`.
    pub fn match_range(
        &self,
        path: &str,
        target_type: DataType,
        range: &ValueRange,
    ) -> (RoaringBitmap, RoaringBitmap) {
        let path = normalize_path(path);
        let mut hits = RoaringBitmap::new();
        let mut uncertain = self.overflow_path_docs.clone();
        let Some(pb) = self.paths.get(path) else {
            return (hits, uncertain);
        };
        uncertain |= &pb.overflow_docs;
        match target_type {
            DataType::Int64 => {
                if (pb.type_mask & TYPE_INT64) == 0 {
                    return (hits, uncertain);
                }
                let lo = match &range.lower {
                    Bound::Unbounded => Bound::Included(Value::Int64(i64::MIN)),
                    Bound::Included(v) => Bound::Included(v.clone()),
                    Bound::Excluded(v) => Bound::Excluded(v.clone()),
                };
                let hi = match &range.upper {
                    Bound::Unbounded => Bound::Included(Value::Int64(i64::MAX)),
                    Bound::Included(v) => Bound::Included(v.clone()),
                    Bound::Excluded(v) => Bound::Excluded(v.clone()),
                };
                if lower_exceeds_upper(&lo, &hi) {
                    return (hits, uncertain);
                }
                for (k, bm) in pb.values.range((lo, hi)) {
                    if matches!(k, Value::Int64(_)) {
                        hits |= bm;
                    }
                }
            }
            DataType::Bool => {
                if (pb.type_mask & TYPE_BOOL) == 0 {
                    return (hits, uncertain);
                }
                for b in [false, true] {
                    let v = Value::Bool(b);
                    if value_in_range(&v, &range.lower, &range.upper)
                        && let Some(bm) = pb.values.get(&v)
                    {
                        hits |= bm;
                    }
                }
            }
            DataType::Text => {
                if (pb.type_mask & !TYPE_TEXT) == 0 {
                    if !lower_exceeds_upper(&range.lower, &range.upper) {
                        for (k, bm) in pb.values.range((range.lower.clone(), range.upper.clone())) {
                            if matches!(k, Value::Text(_)) {
                                hits |= bm;
                            }
                        }
                    }
                } else {
                    for (k, bm) in &pb.values {
                        let coerced = coerce_shredded_scalar(k, DataType::Text);
                        if coerced != Value::Null
                            && value_in_range(&coerced, &range.lower, &range.upper)
                        {
                            hits |= bm;
                        }
                    }
                }
            }
            DataType::Float64 => {
                for (k, bm) in &pb.values {
                    let coerced = coerce_shredded_scalar(k, DataType::Float64);
                    if coerced != Value::Null
                        && value_in_range(&coerced, &range.lower, &range.upper)
                    {
                        hits |= bm;
                    }
                }
            }
            _ => {}
        }
        (hits, uncertain)
    }

    /// Counts distinct scalar values of `path` within `base` (`RoaringBitmap` of candidate rows).
    ///
    /// Returns `(counts, uncertain_docs_in_base)` where `counts` is sorted in [`Value`] order with
    /// zero counts omitted, and `uncertain_docs_in_base` are rows in `base` that overflowed
    /// cardinality caps and must be counted from row storage.
    pub fn count_path(
        &self,
        path: &str,
        base: &RoaringBitmap,
    ) -> (Vec<(Value, usize)>, RoaringBitmap) {
        let path = normalize_path(path);
        let mut uncertain = &self.overflow_path_docs & base;
        let Some(pb) = self.paths.get(path) else {
            return (Vec::new(), uncertain);
        };
        if !pb.overflow_docs.is_empty() {
            uncertain |= &pb.overflow_docs & base;
        }
        let mut counts = Vec::new();
        for (val, bm) in &pb.values {
            let n = bm.intersection_len(base);
            if n > 0 {
                counts.push((val.clone(), usize::try_from(n).unwrap_or(usize::MAX)));
            }
        }
        (counts, uncertain)
    }

    /// Streams the index in `RZJBM\0\0\x01` format with `persisted_ts` and a trailing CRC32C
    /// checksum directly through `write_chunk` using a bounded scratch buffer (zero contiguous
    /// whole-file `Vec<u8>` allocation).
    pub fn write_with_ts(
        &self,
        persisted_ts: u64,
        write_chunk: impl FnMut(&[u8]) -> Result<()>,
    ) -> Result<()> {
        let mut w = JbmStreamWriter::new(write_chunk);
        let mut bm_buf = Vec::new();
        w.write(MAGIC_V1)?;
        w.write(&persisted_ts.to_le_bytes())?;
        write_bitmap_stream(&mut w, &self.live_docs, &mut bm_buf)?;
        write_bitmap_stream(&mut w, &self.overflow_path_docs, &mut bm_buf)?;
        let path_count = u32::try_from(self.paths.len())
            .map_err(|_| corrupt("json bitmap path count overflow"))?;
        w.write(&path_count.to_le_bytes())?;
        for (path, pb) in &self.paths {
            let plen = u32::try_from(path.len())
                .map_err(|_| corrupt("json bitmap path length overflow"))?;
            w.write(&plen.to_le_bytes())?;
            w.write(path.as_bytes())?;
            write_bitmap_stream(&mut w, &pb.overflow_docs, &mut bm_buf)?;
            let vcount = u32::try_from(pb.values.len())
                .map_err(|_| corrupt("json bitmap value count overflow"))?;
            w.write(&vcount.to_le_bytes())?;
            for (val, bm) in &pb.values {
                write_scalar_stream(&mut w, val)?;
                write_bitmap_stream(&mut w, bm, &mut bm_buf)?;
            }
        }
        w.finish_with_crc()
    }

    /// Serializes the index with `persisted_ts` and a trailing CRC32C checksum (`RZJBM\0\0\x01`).
    pub fn encode_with_ts(&self, persisted_ts: u64) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(256);
        self.write_with_ts(persisted_ts, |chunk| {
            out.extend_from_slice(chunk);
            Ok(())
        })?;
        Ok(out)
    }

    /// Decodes a CRC32C-checked `RZJBM\0\0\x01` payload, returning `(persisted_ts, index)`.
    ///
    /// Rejects truncated inputs, unknown versions, CRC mismatches, non-canonical floats, invalid
    /// UTF-8, and trailing bytes.
    pub fn decode_with_ts(bytes: &[u8]) -> Result<(u64, Self)> {
        if bytes.len() < 20 {
            return Err(corrupt("truncated header/trailer"));
        }
        let body_len = bytes.len() - 4;
        let expected_crc = u32::from_le_bytes(
            bytes[body_len..]
                .try_into()
                .map_err(|_| corrupt("truncated crc"))?,
        );
        let actual_crc = rizzdb_log::crc32c(&bytes[..body_len]);
        if actual_crc != expected_crc {
            return Err(corrupt("crc32c mismatch"));
        }
        let mut r = SliceReader::new(&bytes[..body_len]);
        let magic = r.take(8)?;
        if magic[..7] != MAGIC_V1[..7] {
            return Err(corrupt("bad magic"));
        }
        if magic[7] != MAGIC_V1[7] {
            return Err(corrupt("unsupported format version"));
        }
        let persisted_ts = r.u64()?;
        let live_docs = read_bitmap(&mut r)?;
        let overflow_path_docs = read_bitmap(&mut r)?;
        let path_count = r.u32()? as usize;
        if path_count > MAX_JSON_BITMAP_PATHS {
            return Err(corrupt("path count exceeds limit"));
        }
        let mut index = Self {
            live_docs,
            overflow_path_docs,
            ..Self::default()
        };
        for _ in 0..path_count {
            let plen = r.u32()? as usize;
            if plen == 0 || plen > MAX_JSON_BITMAP_PATH_LEN {
                return Err(corrupt("invalid path length"));
            }
            let pbytes = r.take(plen)?;
            let path = std::str::from_utf8(pbytes)
                .map_err(|_| corrupt("invalid utf-8 path"))?
                .to_owned();
            let overflow_docs = read_bitmap(&mut r)?;
            let vcount = r.u32()? as usize;
            if vcount > MAX_JSON_BITMAP_VALUES_PER_PATH {
                return Err(corrupt("value count exceeds limit"));
            }
            let mut pb = PathBitmap {
                values: BTreeMap::new(),
                overflow_docs,
                type_mask: 0,
                budget_spilled: false,
            };
            for _ in 0..vcount {
                let val = read_scalar(&mut r)?;
                let bm = read_bitmap(&mut r)?;
                pb.type_mask |= scalar_type_bit(&val);
                pb.values.insert(val, bm);
            }
            index.paths.insert(path, pb);
        }
        if !r.is_empty() {
            return Err(corrupt("trailing bytes"));
        }
        index.approx_bytes = index.stats().memory_bytes;
        Ok((persisted_ts, index))
    }
}

const STREAM_FLUSH_BYTES: usize = 64 * 1024;

struct JbmStreamWriter<F: FnMut(&[u8]) -> Result<()>> {
    buf: Vec<u8>,
    crc: u32,
    sink: F,
}

impl<F: FnMut(&[u8]) -> Result<()>> JbmStreamWriter<F> {
    fn new(sink: F) -> Self {
        Self {
            buf: Vec::with_capacity(STREAM_FLUSH_BYTES),
            crc: 0,
            sink,
        }
    }

    fn flush(&mut self) -> Result<()> {
        if !self.buf.is_empty() {
            (self.sink)(&self.buf)?;
            self.buf.clear();
        }
        Ok(())
    }

    fn write(&mut self, bytes: &[u8]) -> Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        self.crc = rizzdb_log::crc32c_append(self.crc, bytes);
        if self.buf.len() + bytes.len() > STREAM_FLUSH_BYTES {
            self.flush()?;
            if bytes.len() >= STREAM_FLUSH_BYTES {
                return (self.sink)(bytes);
            }
        }
        self.buf.extend_from_slice(bytes);
        Ok(())
    }

    fn finish_with_crc(mut self) -> Result<()> {
        let crc_bytes = self.crc.to_le_bytes();
        if self.buf.len() + crc_bytes.len() > STREAM_FLUSH_BYTES {
            self.flush()?;
        }
        self.buf.extend_from_slice(&crc_bytes);
        self.flush()
    }
}

fn corrupt(reason: impl Into<String>) -> Error {
    Error::StorageCorrupted {
        file: "json_bitmap".to_owned(),
        offset: 0,
        reason: reason.into(),
    }
}

fn lower_exceeds_upper(lo: &Bound<Value>, hi: &Bound<Value>) -> bool {
    match (lo, hi) {
        (Bound::Included(a), Bound::Included(b)) => a > b,
        (Bound::Included(a), Bound::Excluded(b))
        | (Bound::Excluded(a), Bound::Included(b))
        | (Bound::Excluded(a), Bound::Excluded(b)) => a >= b,
        _ => false,
    }
}

fn write_bitmap_stream<F: FnMut(&[u8]) -> Result<()>>(
    w: &mut JbmStreamWriter<F>,
    bm: &RoaringBitmap,
    scratch: &mut Vec<u8>,
) -> Result<()> {
    scratch.clear();
    bm.serialize_into(&mut *scratch)
        .map_err(|e| corrupt(format!("serialize roaring bitmap: {e}")))?;
    let len =
        u32::try_from(scratch.len()).map_err(|_| corrupt("roaring bitmap length overflow"))?;
    w.write(&len.to_le_bytes())?;
    w.write(scratch)
}

fn read_bitmap(r: &mut SliceReader<'_>) -> Result<RoaringBitmap> {
    let len = r.u32()? as usize;
    let slice = r.take(len)?;
    crate::validate_and_deserialize_roaring(slice)
        .map_err(|reason| corrupt(format!("corrupt roaring bitmap: {reason}")))
}

fn write_scalar_stream<F: FnMut(&[u8]) -> Result<()>>(
    w: &mut JbmStreamWriter<F>,
    val: &Value,
) -> Result<()> {
    match val {
        Value::Bool(b) => w.write(&[1, u8::from(*b)])?,
        Value::Int64(n) => {
            let mut b = [0u8; 9];
            b[0] = 2;
            b[1..].copy_from_slice(&n.to_le_bytes());
            w.write(&b)?;
        }
        Value::Float64(f) => {
            let mut b = [0u8; 9];
            b[0] = 3;
            b[1..].copy_from_slice(&f.get().to_bits().to_le_bytes());
            w.write(&b)?;
        }
        Value::Text(s) => {
            let len =
                u32::try_from(s.len()).map_err(|_| corrupt("json bitmap text length overflow"))?;
            let mut hdr = [0u8; 5];
            hdr[0] = 4;
            hdr[1..].copy_from_slice(&len.to_le_bytes());
            w.write(&hdr)?;
            w.write(s.as_bytes())?;
        }
        _ => {
            return Err(corrupt("non-scalar value in json bitmap"));
        }
    }
    Ok(())
}

fn read_scalar(r: &mut SliceReader<'_>) -> Result<Value> {
    let tag = r.u8()?;
    match tag {
        1 => {
            let b = r.u8()?;
            if b > 1 {
                return Err(corrupt("invalid bool byte"));
            }
            Ok(Value::Bool(b != 0))
        }
        2 => Ok(Value::Int64(i64::from_le_bytes(
            r.take(8)?.try_into().expect("8"),
        ))),
        3 => {
            let bits = u64::from_le_bytes(r.take(8)?.try_into().expect("8"));
            let f = F64::new(f64::from_bits(bits));
            if f.get().to_bits() != bits {
                return Err(corrupt("non-canonical float"));
            }
            Ok(Value::Float64(f))
        }
        4 => {
            let len = r.u32()? as usize;
            let s =
                std::str::from_utf8(r.take(len)?).map_err(|_| corrupt("invalid utf-8 string"))?;
            Ok(Value::text(s))
        }
        _ => Err(corrupt(format!("invalid scalar tag {tag}"))),
    }
}

struct SliceReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> SliceReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn is_empty(&self) -> bool {
        self.pos == self.data.len()
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| corrupt("length overflow"))?;
        if end > self.data.len() {
            return Err(corrupt("unexpected eof"));
        }
        let out = &self.data[self.pos..end];
        self.pos = end;
        Ok(out)
    }

    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().expect("4")))
    }

    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().expect("8")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rizzdb_core::ColumnId;

    #[test]
    fn insert_update_delete_range_and_count() {
        let mut idx = JsonBitmapIndex::new();
        idx.insert_doc_json(
            1,
            Some(&Json::parse(r#"{"cpu":"M4 Pro","ram_gb":32,"touch":true}"#).unwrap()),
        );
        idx.insert_doc_json(
            2,
            Some(&Json::parse(r#"{"cpu":"M4 Max","ram_gb":64,"touch":false}"#).unwrap()),
        );
        idx.insert_doc_json(
            3,
            Some(&Json::parse(r#"{"cpu":"M4 Pro","ram_gb":16,"touch":true}"#).unwrap()),
        );
        idx.insert_doc_json(4, None);

        assert_eq!(idx.doc_count(), 4);

        let (hits, unc) = idx.match_values("cpu", &[Value::text("M4 Pro")]);
        assert!(unc.is_empty());
        assert_eq!(hits.iter().collect::<Vec<_>>(), vec![1, 3]);

        let (hits, unc) = idx.match_range(
            "ram_gb",
            DataType::Int64,
            &ValueRange {
                column: ColumnId::ZERO,
                lower: Bound::Included(Value::Int64(24)),
                upper: Bound::Included(Value::Int64(64)),
            },
        );
        assert!(unc.is_empty());
        assert_eq!(hits.iter().collect::<Vec<_>>(), vec![1, 2]);

        let (hits, unc) = idx.match_range(
            "ram_gb",
            DataType::Float64,
            &ValueRange {
                column: ColumnId::ZERO,
                lower: Bound::Included(Value::float(32.0)),
                upper: Bound::Unbounded,
            },
        );
        assert!(unc.is_empty());
        assert_eq!(hits.iter().collect::<Vec<_>>(), vec![1, 2]);

        // Update doc 1 and delete doc 3.
        idx.insert_doc_json(
            1,
            Some(&Json::parse(r#"{"cpu":"Ryzen 9","ram_gb":128,"touch":false}"#).unwrap()),
        );
        idx.remove_doc(3);

        let (counts, unc) = idx.count_path("cpu", idx.live_docs());
        assert!(unc.is_empty());
        assert_eq!(
            counts,
            vec![(Value::text("M4 Max"), 1), (Value::text("Ryzen 9"), 1)]
        );
        assert_eq!(idx.doc_count(), 3);
    }

    #[test]
    fn overflow_caps_flag_uncertain_docs() {
        let mut idx = JsonBitmapIndex::new();
        idx.insert_doc_pairs_with_caps(1, vec![("k".to_owned(), Value::Int64(10))], 2, 1);
        idx.insert_doc_pairs_with_caps(2, vec![("k".to_owned(), Value::Int64(20))], 2, 1);
        let (hits, unc) = idx.match_values("k", &[Value::Int64(20)]);
        assert!(hits.is_empty());
        assert!(unc.contains(2));

        // Removing doc 2 clears its overflow entry.
        idx.remove_doc(2);
        let (_, unc) = idx.match_values("k", &[Value::Int64(20)]);
        assert!(unc.is_empty());
    }

    #[test]
    fn encode_decode_round_trip_and_corruption_rejected() {
        let mut idx = JsonBitmapIndex::new();
        idx.insert_doc_json(
            10,
            Some(&Json::parse(r#"{"brand":"Kinetix","weight":1.45,"ok":true,"n":42}"#).unwrap()),
        );
        idx.insert_doc_json(
            20,
            Some(&Json::parse(r#"{"brand":"Solstice","weight":2.1,"ok":false,"n":7}"#).unwrap()),
        );
        let bytes = idx.encode_with_ts(99).unwrap();
        assert_eq!(&bytes[..8], b"RZJBM\0\0\x01");
        let (ts, decoded) = JsonBitmapIndex::decode_with_ts(&bytes).unwrap();
        assert_eq!(ts, 99);
        assert_eq!(decoded.doc_count(), 2);
        let (hits, unc) = decoded.match_values("brand", &[Value::text("Kinetix")]);
        assert!(unc.is_empty());
        assert_eq!(hits.iter().collect::<Vec<_>>(), vec![10]);

        // Legacy 4-byte `RJBM` magic and unknown format version are rejected (resealed CRC).
        for patch in [
            |buf: &mut [u8]| buf[..8].copy_from_slice(b"RJBM\x01\0\0\0"),
            |buf: &mut [u8]| buf[7] = 2,
        ] {
            let mut patched = bytes.clone();
            patch(&mut patched);
            let body_len = patched.len() - 4;
            let crc = rizzdb_log::crc32c(&patched[..body_len]);
            patched[body_len..].copy_from_slice(&crc.to_le_bytes());
            assert!(JsonBitmapIndex::decode_with_ts(&patched).is_err());
        }

        // Corruption: flip one byte.
        let mut bad = bytes.clone();
        bad[10] ^= 0xFF;
        assert!(JsonBitmapIndex::decode_with_ts(&bad).is_err());

        // Truncation.
        assert!(JsonBitmapIndex::decode_with_ts(&bytes[..bytes.len() - 1]).is_err());

        // Trailing byte.
        let mut trailing = bytes;
        trailing.push(0);
        assert!(JsonBitmapIndex::decode_with_ts(&trailing).is_err());
    }

    #[test]
    fn shredded_column_build_matches_insert_doc_json() {
        let docs: Vec<Option<Json>> = vec![
            Some(
                Json::parse(r#"{"brand":"Kinetix","ram":32,"ok":true,"w":1.5,"tags":[1,2]}"#)
                    .unwrap(),
            ),
            None,
            Some(Json::parse(r#"{"brand":"Solis","ram":64,"ok":false,"w":2.25}"#).unwrap()),
            Some(
                Json::parse(r#"{"brand":"Kinetix","ram":32,"ok":true,"extra":"2.5\" SATA"}"#)
                    .unwrap(),
            ),
        ];
        let doc_ids = [10u32, 11, 12, 13];

        let mut inc = JsonBitmapIndex::new();
        for (&id, doc) in doc_ids.iter().zip(docs.iter()) {
            inc.insert_doc_json(id, doc.as_ref());
        }

        let mut bulk = JsonBitmapIndex::new();
        bulk.add_live_docs(&doc_ids);
        let non_null_ids: Vec<u32> = doc_ids
            .iter()
            .zip(docs.iter())
            .filter_map(|(&id, d)| d.as_ref().map(|_| id))
            .collect();
        let non_null_docs: Vec<&Json> = docs.iter().filter_map(Option::as_ref).collect();
        let shredded = rizzdb_core::shred_json_batch(&non_null_docs, 16)
            .unwrap()
            .unwrap();
        for sc in &shredded.subcolumns {
            // Exercise both Dict-encoded text and plain/typed subcolumns.
            let col = sc.column.to_dict().unwrap_or_else(|| sc.column.clone());
            bulk.insert_shredded_column(&sc.path, &col, &non_null_ids);
        }
        if let Some(res) = &shredded.residual
            && let ColumnVec::Json(v) = res.data()
        {
            for ((j_val, &valid), &id) in
                v.iter().zip(res.validity().iter()).zip(non_null_ids.iter())
            {
                if valid {
                    bulk.insert_residual_json(id, j_val);
                }
            }
        }

        assert_eq!(
            bulk.encode_with_ts(77).unwrap(),
            inc.encode_with_ts(77).unwrap(),
            "shredded column build must produce byte-identical JsonBitmapIndex"
        );

        let mut shard_a = JsonBitmapIndex::new();
        let mut shard_b = JsonBitmapIndex::new();
        for (i, (&id, doc)) in doc_ids.iter().zip(docs.iter()).enumerate() {
            if i < 2 {
                shard_a.insert_doc_json(id, doc.as_ref());
            } else {
                shard_b.insert_doc_json(id, doc.as_ref());
            }
        }
        shard_a.merge_disjoint(shard_b);
        assert_eq!(
            shard_a.encode_with_ts(77).unwrap(),
            inc.encode_with_ts(77).unwrap(),
            "merged disjoint JsonBitmapIndex shards must be byte-identical to single build"
        );
    }

    #[test]
    fn match_values_float64_matches_large_int64_keys_above_2_pow_53() {
        let mut idx = JsonBitmapIndex::new();
        let docs: &[(u32, Value)] = &[
            (1, Value::Int64(9_007_199_254_740_992)), // 2^53
            (2, Value::Int64(9_007_199_254_740_993)), // 2^53 + 1 -> rounds to 2^53
            (3, Value::Int64(9_007_199_254_740_994)), // 2^53 + 2 -> exact float
            (4, Value::Int64(i64::MAX)),              // rounds to 2^63
            (5, Value::Int64(i64::MAX - 2048)),       // rounds below 2^63
            (6, Value::Int64(i64::MIN)),              // exact -2^63
            (7, Value::Int64(i64::MIN + 1)),          // rounds to -2^63
            (8, Value::float(9_007_199_254_740_992.0)),
        ];
        for (doc_id, v) in docs {
            idx.insert_doc_pairs(*doc_id, vec![("x".to_owned(), v.clone())]);
        }

        let probes = [
            Value::float(9_007_199_254_740_992.0),
            Value::float(9_007_199_254_740_994.0),
            Value::float(9_223_372_036_854_775_808.0), // 2^63
            Value::float(-9_223_372_036_854_775_808.0), // -2^63
            Value::Int64(9_007_199_254_740_993),
            Value::Int64(i64::MAX),
            Value::Int64(i64::MIN),
        ];
        for probe in &probes {
            let (hits, unc) = idx.match_values("x", std::slice::from_ref(probe));
            assert!(unc.is_empty());
            let got: Vec<u32> = hits.iter().collect();
            let expected: Vec<u32> = docs
                .iter()
                .filter(|(_, v)| {
                    *v == *probe
                        || (matches!(probe, Value::Float64(_))
                            && coerce_shredded_scalar(v, DataType::Float64) == *probe)
                })
                .map(|(id, _)| *id)
                .collect();
            assert_eq!(
                got, expected,
                "match_values({probe:?}) must match row coercion semantics"
            );
            if matches!(probe, Value::Float64(_)) {
                let range = ValueRange {
                    column: rizzdb_core::ColumnId::ZERO,
                    lower: Bound::Included(probe.clone()),
                    upper: Bound::Included(probe.clone()),
                };
                let (range_hits, range_unc) = idx.match_range("x", DataType::Float64, &range);
                assert!(range_unc.is_empty());
                assert_eq!(
                    got,
                    range_hits.iter().collect::<Vec<u32>>(),
                    "match_values({probe:?}) must match match_range(Float64, [v, v])"
                );
            }
        }
    }

    #[test]
    fn validate_roaring_rejects_empty_run_and_unsorted_or_duplicate_keys() {
        // Craft the 23-byte portable Roaring bitmap accepted by roaring 0.10.12:
        // cookie = 12347 | (2 << 16) (size=3, has_offsets=false), run_bitmap=[0x01],
        // container 0: run container key=0, card_m1=0, n_runs=0 (empty run container),
        // container 1: array key=1, card_m1=0, [5],
        // container 2: array key=1 (duplicate key), card_m1=0, [3].
        let mut bad_empty_run_and_dup = Vec::new();
        bad_empty_run_and_dup.extend_from_slice(&(12_347u32 | (2u32 << 16)).to_le_bytes());
        bad_empty_run_and_dup.push(0x01); // container 0 is run
        bad_empty_run_and_dup.extend_from_slice(&0u16.to_le_bytes());
        bad_empty_run_and_dup.extend_from_slice(&0u16.to_le_bytes());
        bad_empty_run_and_dup.extend_from_slice(&1u16.to_le_bytes());
        bad_empty_run_and_dup.extend_from_slice(&0u16.to_le_bytes());
        bad_empty_run_and_dup.extend_from_slice(&1u16.to_le_bytes());
        bad_empty_run_and_dup.extend_from_slice(&0u16.to_le_bytes());
        bad_empty_run_and_dup.extend_from_slice(&0u16.to_le_bytes()); // n_runs = 0!
        bad_empty_run_and_dup.extend_from_slice(&5u16.to_le_bytes());
        bad_empty_run_and_dup.extend_from_slice(&3u16.to_le_bytes());
        assert!(crate::validate_and_deserialize_roaring(&bad_empty_run_and_dup).is_err());

        // Single empty run container (`n_runs = 0`).
        let mut single_empty_run = Vec::new();
        single_empty_run.extend_from_slice(&12_347u32.to_le_bytes()); // size=1
        single_empty_run.push(0x01);
        single_empty_run.extend_from_slice(&0u16.to_le_bytes());
        single_empty_run.extend_from_slice(&0u16.to_le_bytes());
        single_empty_run.extend_from_slice(&0u16.to_le_bytes()); // n_runs = 0
        assert!(crate::validate_and_deserialize_roaring(&single_empty_run).is_err());

        // Descending keys [1, 0] in cookie=12346 format.
        let mut descending_keys = Vec::new();
        descending_keys.extend_from_slice(&12_346u32.to_le_bytes());
        descending_keys.extend_from_slice(&2u32.to_le_bytes());
        descending_keys.extend_from_slice(&1u16.to_le_bytes());
        descending_keys.extend_from_slice(&0u16.to_le_bytes());
        descending_keys.extend_from_slice(&0u16.to_le_bytes());
        descending_keys.extend_from_slice(&0u16.to_le_bytes());
        descending_keys.extend_from_slice(&24u32.to_le_bytes());
        descending_keys.extend_from_slice(&26u32.to_le_bytes());
        descending_keys.extend_from_slice(&1u16.to_le_bytes());
        descending_keys.extend_from_slice(&2u16.to_le_bytes());
        assert!(crate::validate_and_deserialize_roaring(&descending_keys).is_err());

        // Embed `bad_empty_run_and_dup` as `live_docs` inside a CRC-valid `.jbm` file and verify
        // `JsonBitmapIndex::decode_with_ts` rejects it as StorageCorrupted.
        let mut jbm = Vec::new();
        jbm.extend_from_slice(b"RZJBM\0\0\x01");
        jbm.extend_from_slice(&1u64.to_le_bytes()); // ts
        jbm.extend_from_slice(&(bad_empty_run_and_dup.len() as u32).to_le_bytes());
        jbm.extend_from_slice(&bad_empty_run_and_dup);
        // Empty overflow_path_docs + 0 paths
        let empty = RoaringBitmap::new();
        let mut empty_buf = Vec::new();
        empty.serialize_into(&mut empty_buf).unwrap();
        jbm.extend_from_slice(&(empty_buf.len() as u32).to_le_bytes());
        jbm.extend_from_slice(&empty_buf);
        jbm.extend_from_slice(&0u32.to_le_bytes()); // path count = 0
        let crc = rizzdb_log::crc32c(&jbm);
        jbm.extend_from_slice(&crc.to_le_bytes());
        assert!(matches!(
            JsonBitmapIndex::decode_with_ts(&jbm),
            Err(Error::StorageCorrupted { .. })
        ));
    }

    #[test]
    fn text_length_cap_budget_spill_and_streaming_roundtrip() {
        // 1. Text values > MAX_JSON_BITMAP_TEXT_LEN spill to per-path overflow_docs without
        //    storing multi-KiB strings in the value map.
        let mut idx = JsonBitmapIndex::new();
        let big = "a".repeat(MAX_JSON_BITMAP_TEXT_LEN + 256);
        let j_big = Json::parse(&format!(r#"{{"bio":"{big}","tag":"ok"}}"#)).unwrap();
        idx.insert_doc_json(1, Some(&j_big));
        assert!(
            idx.stats().memory_bytes < MAX_JSON_BITMAP_TEXT_LEN,
            "oversized text must not be stored in JsonBitmapIndex value map, got {} bytes",
            idx.stats().memory_bytes
        );
        let (hits, unc) = idx.match_values("bio", &[Value::text(&big)]);
        assert!(hits.is_empty());
        assert!(
            unc.contains(1),
            "oversized text doc must be in overflow_docs"
        );
        let (hits_tag, unc_tag) = idx.match_values("tag", &[Value::text("ok")]);
        assert!(hits_tag.contains(1));
        assert!(unc_tag.is_empty());

        // 2. Per-index `max_bytes` cap spills the largest path to overflow_docs while preserving
        //    smaller paths and zero false negatives across match_values, match_range, and count_path.
        let mut bounded = JsonBitmapIndex::new().with_max_bytes(4 * 1024);
        for id in 0..200u32 {
            let payload = format!("v{id:04}_{}", "z".repeat(120));
            let doc = Json::parse(&format!(
                r#"{{"hot":"{payload}","small":{}}}"#,
                if id % 2 == 0 { "true" } else { "false" }
            ))
            .unwrap();
            bounded.insert_doc_json(id, Some(&doc));
        }
        assert!(
            bounded.stats().memory_bytes <= 4 * 1024,
            "JsonBitmapIndex exceeded max_bytes: {} > 4096",
            bounded.stats().memory_bytes
        );
        let probe_val = Value::text(&format!("v0042_{}", "z".repeat(120)));
        let (h_hot, u_hot) = bounded.match_values("hot", &[probe_val]);
        assert!(
            h_hot.contains(42) || u_hot.contains(42),
            "spilled path must still report doc 42 in hits or uncertain"
        );
        let (counts, u_cnt) = bounded.count_path("hot", bounded.live_docs());
        let covered: usize = counts.iter().map(|(_, n)| *n).sum::<usize>() + u_cnt.len() as usize;
        assert_eq!(covered, 200);
        let (h_small, u_small) = bounded.match_values("small", &[Value::Bool(true)]);
        assert_eq!(h_small.len(), 100);
        assert!(
            u_small.is_empty(),
            "small path must stay exact when hot path spills"
        );

        // 3. Streaming `write_with_ts` matches `encode_with_ts` byte-for-byte and decodes cleanly.
        let mut streamed = Vec::new();
        let mut chunks = 0usize;
        bounded
            .write_with_ts(777, |chunk| {
                chunks += 1;
                streamed.extend_from_slice(chunk);
                Ok(())
            })
            .unwrap();
        assert!(chunks >= 1);
        assert_eq!(streamed, bounded.encode_with_ts(777).unwrap());
        let (ts, decoded) = JsonBitmapIndex::decode_with_ts(&streamed).unwrap();
        assert_eq!(ts, 777);
        assert_eq!(decoded.doc_count(), 200);
    }
}
