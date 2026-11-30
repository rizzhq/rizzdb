//! The writer's private tables of one position: value codes and the latest code
//! per row.

use std::collections::BTreeMap;

use rizzdb_core::Value;

/// Values per page of [`ValueCodes`].
const VALUE_PAGE: usize = 1_024;

/// Value ↔ `u32` code, per index. Codes are never freed: an index interns at most `limit`
/// distinct values over its lifetime (a rebuild starts afresh); exceeding it is an assertion,
/// i.e. a disconnect (failure semantics). Freeing unused codes is a known gap (Phase 17).
///
/// Each value is stored once, in fixed pages of `VALUE_PAGE` (the commit section never
/// reallocates value data, only the page table); the reverse map is a `BTreeMap` from the
/// value's hash to its code(s), which grows by one node at a time instead of rehashing the
/// whole map inside the commit section (code review of items 6 and 7, finding 3).
pub struct ValueCodes {
    pages: Vec<Vec<Value>>,
    len: u32,
    by_hash: BTreeMap<u64, Codes>,
    /// The most distinct values the index may intern (the code limit; X6).
    pub(crate) limit: u32,
    /// Heap bytes of the interned values' strings (Text and Json).
    string_bytes: usize,
}

/// Heap bytes of a value outside its slot (Text and Json strings).
fn value_heap(v: &Value) -> usize {
    match v {
        Value::Text(s) => s.len(),
        Value::Json(j) => j.as_str().len(),
        _ => 0,
    }
}

/// The codes of the values with one hash (more than one only on a collision).
enum Codes {
    One(u32),
    Many(Vec<u32>),
}

/// A fixed-key hash of `v` (deterministic; collisions are resolved by comparing values).
fn value_hash(v: &Value) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::hash::DefaultHasher::new();
    v.hash(&mut h);
    h.finish()
}

impl ValueCodes {
    /// No codes; at most `limit`, capped at `u32::MAX − 1` so that no code is one of the
    /// sentinels of [`LatestValues`] (`NONE = u32::MAX`, `UNKNOWN = u32::MAX − 1`).
    pub fn new(limit: u32) -> Self {
        Self {
            pages: Vec::new(),
            len: 0,
            by_hash: BTreeMap::new(),
            limit: limit.min(UNKNOWN),
            string_bytes: 0,
        }
    }

    /// Heap bytes (estimate): value pages, strings, and about 64 bytes per hash-map entry.
    pub(crate) fn heap_bytes(&self) -> usize {
        self.pages.len() * VALUE_PAGE * std::mem::size_of::<Value>()
            + self.string_bytes
            + self.by_hash.len() * 64
    }

    /// The code of `v`, if interned.
    #[inline]
    pub(crate) fn code_of(&self, v: &Value) -> Option<u32> {
        match self.by_hash.get(&value_hash(v))? {
            Codes::One(c) => (self.value(*c) == v).then_some(*c),
            Codes::Many(cs) => cs.iter().copied().find(|c| self.value(*c) == v),
        }
    }

    /// The code of `v`, interning it.
    ///
    /// # Panics
    ///
    /// If `limit` distinct values are interned already (caught as a failed apply or build).
    #[inline]
    pub(crate) fn intern(&mut self, v: &Value) -> u32 {
        self.try_intern(v).unwrap_or_else(|| {
            panic!(
                "engine limit: an index interns at most {} distinct values",
                self.limit
            )
        })
    }

    /// The code of `v`, interning it; `None` (nothing interned) if `limit` distinct values are
    /// interned already (the end-of-replay settle returns an error instead of panicking, code
    /// review of item 4, L3).
    pub(crate) fn try_intern(&mut self, v: &Value) -> Option<u32> {
        if let Some(code) = self.code_of(v) {
            return Some(code);
        }
        let hash = value_hash(v);
        let code = Some(self.len).filter(|c| *c < self.limit)?;
        if self.pages.last().is_none_or(|p| p.len() == VALUE_PAGE) {
            self.pages.push(Vec::with_capacity(VALUE_PAGE));
        }
        self.pages
            .last_mut()
            .expect("a page with room")
            .push(v.clone());
        self.len += 1;
        self.string_bytes += value_heap(v);
        match self.by_hash.entry(hash) {
            std::collections::btree_map::Entry::Vacant(e) => {
                e.insert(Codes::One(code));
            }
            std::collections::btree_map::Entry::Occupied(mut e) => {
                let codes = e.get_mut();
                *codes = match codes {
                    Codes::One(c) => Codes::Many(vec![*c, code]),
                    Codes::Many(cs) => Codes::Many(cs.iter().copied().chain([code]).collect()),
                };
            }
        }
        Some(code)
    }

    /// The value of `code`.
    #[inline]
    pub fn value(&self, code: u32) -> &Value {
        let code = code as usize;
        &self.pages[code / VALUE_PAGE][code % VALUE_PAGE]
    }
}

/// The "no value" code (a deleted or never inserted row).
const NONE: u32 = u32::MAX;
/// The "not resolved yet" code (Phase 14, "Index file"): the latest value of a row of a loaded
/// D before the end-of-replay settle. Only a writer loaded from a file holds it, and only until
/// [`LoadedIndexWriter::settle_inner`](crate::writer::LoadedIndexWriter::settle_inner);
/// [`ValueCodes`] never hands it out.
const UNKNOWN: u32 = u32::MAX - 1;
/// Rows per page of [`LatestValues`].
const PAGE: usize = 4_096;

/// `RowId.sequence` → code of the row's latest value, in fixed pages of 4 096 (4 B per row;
/// the commit section never reallocates row data: a new page adds one entry to the page map).
///
/// The pages are **sparse** (a map by page number): only pages holding a row exist, so the
/// memory is bounded by the rows present (at most one 16 KiB page per row, the footprint the
/// writer that wrote an index file held), not by the highest sequence. A crafted index file
/// that passes X8 with one row at `2^40` therefore costs one page, not `2^28` (code review of
/// item 4, L2).
#[derive(Default)]
pub struct LatestValues {
    pages: BTreeMap<u64, Box<[u32]>>,
    /// Rows with a known latest value (neither `NONE` nor `UNKNOWN`).
    rows: u64,
}

impl LatestValues {
    fn slot(seq: u64) -> (u64, usize) {
        let page = PAGE as u64;
        (seq / page, (seq % page) as usize)
    }

    fn raw(&self, seq: u64) -> u32 {
        let (page, i) = Self::slot(seq);
        self.pages.get(&page).map_or(NONE, |p| p[i])
    }

    /// The code of `seq`'s latest value (`None` also while it is unresolved).
    #[inline]
    pub fn get(&self, seq: u64) -> Option<u32> {
        Some(self.raw(seq)).filter(|code| *code != NONE && *code != UNKNOWN)
    }

    /// Whether `seq`'s latest value is unresolved (a loaded D row before the settle).
    pub(crate) fn is_unknown(&self, seq: u64) -> bool {
        self.raw(seq) == UNKNOWN
    }

    /// Sets (`Some`) or clears (`None`) the code of `seq`'s latest value; either resolves an
    /// unresolved one.
    #[inline]
    pub(crate) fn set(&mut self, seq: u64, code: Option<u32>) {
        debug_assert!(code.is_none_or(|c| c < UNKNOWN), "a code, not a sentinel");
        self.put(seq, code.unwrap_or(NONE));
    }

    /// Marks `seq`'s latest value unresolved (the index file loader).
    pub(crate) fn set_unknown(&mut self, seq: u64) {
        self.put(seq, UNKNOWN);
    }

    fn put(&mut self, seq: u64, new: u32) {
        let (page, i) = Self::slot(seq);
        if new == NONE && !self.pages.contains_key(&page) {
            return;
        }
        let slot = &mut self
            .pages
            .entry(page)
            .or_insert_with(|| vec![NONE; PAGE].into_boxed_slice())[i];
        let known = |c: u32| c != NONE && c != UNKNOWN;
        match (known(*slot), known(new)) {
            (false, true) => self.rows += 1,
            (true, false) => self.rows -= 1,
            _ => {}
        }
        *slot = new;
    }

    /// Rows with a known latest value.
    pub fn rows(&self) -> u64 {
        self.rows
    }

    /// Heap bytes: the pages and the page map (about 32 bytes per entry).
    pub(crate) fn heap_bytes(&self) -> usize {
        self.pages.len() * (PAGE * 4 + 32)
    }

    /// **Test support** (Phase 29c, B16): one past the last row of the highest page (0 with no
    /// page), a bound for walking every row the table may hold.
    #[cfg(feature = "testing")]
    pub(crate) fn page_bound(&self) -> u64 {
        self.pages
            .keys()
            .next_back()
            .map_or(0, |page| (page + 1) * PAGE as u64)
    }
}
