//! The writer's private tables of one position: value codes and the latest code
//! per row.

use std::collections::BTreeMap;

use rizzdb_core::Value;

use crate::pbitmap::PBitmap;

/// Values per page of [`ValueCodes`].
const VALUE_PAGE: usize = 1_024;

/// Value ↔ `u32` code, per index position. A code is referenced by [`LatestValues`] (at most once
/// per row) and by [`PositionState::dirty_values`](crate::writer::PositionState) (once per dirty
/// row whose dirty code set lists it). When its reference count drops to zero and no bitmap in the
/// root still holds its value, its slot, string bytes, and hash entry are freed and its `u32` code
/// returns to `free` (`pop_first` reuses the lowest free code first so [`LatestValues`] avoids
/// widening under value churn).
///
/// Each value is stored once, in fixed pages of `VALUE_PAGE` (the commit section never
/// reallocates value data, only the page table); the reverse map is a `BTreeMap` from the
/// value's hash to its code(s), which grows by one node at a time instead of rehashing the
/// whole map inside the commit section.
pub struct ValueCodes {
    pages: Vec<Vec<ValueSlot>>,
    allocated: u32,
    free: std::collections::BTreeSet<u32>,
    by_hash: BTreeMap<u64, Codes>,
    /// The most distinct live values the index may intern at once (the code limit; X6).
    pub(crate) limit: u32,
    /// Heap bytes of the live interned values' strings (Text and Json).
    string_bytes: usize,
}

struct ValueSlot {
    value: Option<Value>,
    refs: u64,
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
    /// sentinels of [`LatestValues`] (`NONE = u32::MAX`, `UNKNOWN = u32::MAX − 1`; stored
    /// narrower, each width keeps its own two).
    pub fn new(limit: u32) -> Self {
        Self {
            pages: Vec::new(),
            allocated: 0,
            free: std::collections::BTreeSet::new(),
            by_hash: BTreeMap::new(),
            limit: limit.min(UNKNOWN),
            string_bytes: 0,
        }
    }

    /// Number of currently live interned values.
    #[inline]
    pub fn live_len(&self) -> u32 {
        let free = u32::try_from(self.free.len()).expect("free <= allocated");
        self.allocated - free
    }

    /// Heap bytes (estimate): value pages, live strings, hash-map entries, and free-list nodes.
    pub(crate) fn heap_bytes(&self) -> usize {
        self.pages.len() * VALUE_PAGE * std::mem::size_of::<ValueSlot>()
            + self.string_bytes
            + self.by_hash.len() * 64
            + self.free.len() * 32
    }

    /// **Test support**: heap bytes of the live interned strings (`Text` and `Json`).
    #[cfg(feature = "testing")]
    pub fn string_bytes(&self) -> usize {
        self.string_bytes
    }

    /// **Test support**: slots allocated so far (`live_len() + free.len()`).
    #[cfg(feature = "testing")]
    pub fn allocated_len(&self) -> u32 {
        self.allocated
    }

    /// **Test support**: reference count of `code`.
    #[cfg(feature = "testing")]
    pub fn refs(&self, code: u32) -> u64 {
        let idx = code as usize;
        self.pages[idx / VALUE_PAGE][idx % VALUE_PAGE].refs
    }

    /// **Test support**: whether `code` currently holds a live value.
    #[cfg(feature = "testing")]
    pub fn is_live(&self, code: u32) -> bool {
        let idx = code as usize;
        self.pages
            .get(idx / VALUE_PAGE)
            .and_then(|p| p.get(idx % VALUE_PAGE))
            .is_some_and(|s| s.value.is_some())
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
    /// If `limit` distinct values are interned already (test helpers and validated file loads;
    /// production build, replay, settle, and commit apply use [`Self::try_intern`]).
    #[inline]
    pub(crate) fn intern(&mut self, v: &Value) -> u32 {
        self.try_intern(v).unwrap_or_else(|| {
            panic!(
                "engine limit: an index interns at most {} distinct values",
                self.limit
            )
        })
    }

    /// The code of `v`, interning it; `None` (nothing interned) if `limit` distinct live values
    /// are interned already.
    pub(crate) fn try_intern(&mut self, v: &Value) -> Option<u32> {
        if let Some(code) = self.code_of(v) {
            return Some(code);
        }
        if self.live_len() >= self.limit {
            return None;
        }
        let code = if let Some(&first) = self.free.first()
            && first < self.limit
        {
            let code = self.free.pop_first().expect("checked first");
            let idx = code as usize;
            let slot = &mut self.pages[idx / VALUE_PAGE][idx % VALUE_PAGE];
            debug_assert!(slot.value.is_none() && slot.refs == 0);
            slot.value = Some(v.clone());
            code
        } else if self.allocated < self.limit {
            let code = self.allocated;
            if self.pages.last().is_none_or(|p| p.len() == VALUE_PAGE) {
                self.pages.push(Vec::with_capacity(VALUE_PAGE));
            }
            self.pages
                .last_mut()
                .expect("a page with room")
                .push(ValueSlot {
                    value: Some(v.clone()),
                    refs: 0,
                });
            self.allocated += 1;
            code
        } else {
            return None;
        };
        let hash = value_hash(v);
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

    /// Adds one reference to `code`.
    #[inline]
    pub(crate) fn retain(&mut self, code: u32) {
        self.retain_n(code, 1);
    }

    /// Adds `n` references to `code`.
    #[inline]
    pub(crate) fn retain_n(&mut self, code: u32, n: u64) {
        if n == 0 {
            return;
        }
        let idx = code as usize;
        let slot = &mut self.pages[idx / VALUE_PAGE][idx % VALUE_PAGE];
        debug_assert!(slot.value.is_some(), "retaining a freed code {code}");
        slot.refs += n;
    }

    /// Drops one reference to `code`; returns `true` when its reference count reaches zero.
    #[inline]
    pub(crate) fn release_ref(&mut self, code: u32) -> bool {
        let idx = code as usize;
        let slot = &mut self.pages[idx / VALUE_PAGE][idx % VALUE_PAGE];
        debug_assert!(slot.value.is_some(), "releasing a freed code {code}");
        debug_assert!(slot.refs > 0, "code {code} refcount underflow");
        slot.refs -= 1;
        slot.refs == 0
    }

    /// Frees `code` if its reference count is still zero, clearing its value slot, string bytes,
    /// and reverse-hash entry and returning `code` to `free`.
    pub(crate) fn reclaim_if_unused(&mut self, code: u32) {
        let idx = code as usize;
        if self.pages[idx / VALUE_PAGE][idx % VALUE_PAGE].refs != 0 {
            return;
        }
        let Some(val) = self.pages[idx / VALUE_PAGE][idx % VALUE_PAGE].value.take() else {
            return;
        };
        self.string_bytes -= value_heap(&val);
        let hash = value_hash(&val);
        if let std::collections::btree_map::Entry::Occupied(mut e) = self.by_hash.entry(hash) {
            match e.get_mut() {
                Codes::One(c) => {
                    debug_assert_eq!(*c, code);
                    e.remove();
                }
                Codes::Many(cs) => {
                    cs.retain(|c| *c != code);
                    if cs.len() == 1 {
                        let only = cs[0];
                        *e.get_mut() = Codes::One(only);
                    } else if cs.is_empty() {
                        e.remove();
                    }
                }
            }
        }
        let inserted = self.free.insert(code);
        debug_assert!(inserted, "code {code} freed twice");
    }

    /// The value of `code`.
    #[inline]
    pub fn value(&self, code: u32) -> &Value {
        let code = code as usize;
        self.pages[code / VALUE_PAGE][code % VALUE_PAGE]
            .value
            .as_ref()
            .expect("a live value code")
    }
}

/// The "no value" code (a deleted or never inserted row).
const NONE: u32 = u32::MAX;
/// The "not resolved yet" code: the latest value of a row of a loaded
/// D before the end-of-replay settle. Only a writer loaded from a file holds it, and only until
/// [`LoadedIndexWriter::settle_inner`](crate::writer::LoadedIndexWriter::settle_inner);
/// [`ValueCodes`] never hands it out.
const UNKNOWN: u32 = u32::MAX - 1;
/// Rows per page of [`LatestValues`].
const PAGE: usize = 4_096;

/// `RowId.sequence` → code of the row's latest value, in fixed pages of 4 096 rows (the
/// commit section never reallocates row data: a new page adds one entry to the page map; the
/// one exception is a widening, below).
///
/// **Width.** A code is held in the narrowest of 1, 2 or 4 bytes that holds every code the
/// table was given and its two sentinels (a width's `MAX` is `NONE`, `MAX − 1` is
/// `UNKNOWN`): a bitmap index's columns usually have few values, and at 4 bytes a row per
/// position these tables were most of an index's memory (15 positions of a 1M-row table:
/// 60 MiB). A code past the width widens every page once (the first code ≥ 254, then ≥
/// 65 534): O(rows) at most twice in an index's life.
///
/// The pages are **sparse** (a map by page number): only pages holding a row exist, so the
/// memory is bounded by the rows present (at most one page per row, the footprint the writer
/// that wrote an index file held), not by the highest sequence. A crafted index file that
/// passes X8 with one row at `2^40` therefore costs one page, not `2^28` (code review of item
/// 4, L2).
#[derive(Default)]
pub struct LatestValues {
    pages: BTreeMap<u64, Page>,
    width: Width,
    /// Rows with a known latest value (neither `NONE` nor `UNKNOWN`).
    rows: u64,
}

/// The bytes of a stored code ([`LatestValues`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
enum Width {
    #[default]
    W8,
    W16,
    W32,
}

impl Width {
    /// The narrowest width that holds `code` (a code or a sentinel).
    fn of(code: u32) -> Width {
        if code == NONE || code == UNKNOWN || code < u32::from(u8::MAX) - 1 {
            Width::W8
        } else if code < u32::from(u16::MAX) - 1 {
            Width::W16
        } else {
            Width::W32
        }
    }

    fn bytes(self) -> usize {
        match self {
            Width::W8 => 1,
            Width::W16 => 2,
            Width::W32 => 4,
        }
    }
}

/// One page of codes at the table's width.
enum Page {
    W8(Box<[u8]>),
    W16(Box<[u16]>),
    W32(Box<[u32]>),
}

impl Page {
    fn new(width: Width) -> Self {
        match width {
            Width::W8 => Page::W8(vec![u8::MAX; PAGE].into_boxed_slice()),
            Width::W16 => Page::W16(vec![u16::MAX; PAGE].into_boxed_slice()),
            Width::W32 => Page::W32(vec![u32::MAX; PAGE].into_boxed_slice()),
        }
    }

    /// The code at `i` (sentinels as `NONE` and `UNKNOWN`).
    #[inline]
    fn get(&self, i: usize) -> u32 {
        let (v, none) = match self {
            Page::W8(p) => (u32::from(p[i]), u32::from(u8::MAX)),
            Page::W16(p) => (u32::from(p[i]), u32::from(u16::MAX)),
            Page::W32(p) => return p[i],
        };
        if v == none {
            NONE
        } else if v == none - 1 {
            UNKNOWN
        } else {
            v
        }
    }

    /// Stores `code` (a code the page's width holds, or a sentinel) at `i`.
    #[inline]
    fn set(&mut self, i: usize, code: u32) {
        let stored = |none: u32| match code {
            NONE => none,
            UNKNOWN => none - 1,
            c => c,
        };
        match self {
            Page::W8(p) => {
                p[i] = u8::try_from(stored(u32::from(u8::MAX))).expect("a code of the width");
            }
            Page::W16(p) => {
                p[i] = u16::try_from(stored(u32::from(u16::MAX))).expect("a code of the width");
            }
            Page::W32(p) => p[i] = code,
        }
    }

    /// The page at `width` (wider), the same codes.
    fn widened(&self, width: Width) -> Page {
        let mut out = Page::new(width);
        for i in 0..PAGE {
            out.set(i, self.get(i));
        }
        out
    }
}

impl LatestValues {
    fn slot(seq: u64) -> (u64, usize) {
        let page = PAGE as u64;
        (seq / page, (seq % page) as usize)
    }

    fn raw(&self, seq: u64) -> u32 {
        let (page, i) = Self::slot(seq);
        self.pages.get(&page).map_or(NONE, |p| p.get(i))
    }

    /// Widens every page to hold `code`, if it does not already.
    fn hold(&mut self, code: u32) {
        let need = Width::of(code);
        if need <= self.width {
            return;
        }
        self.width = need;
        for page in self.pages.values_mut() {
            *page = page.widened(need);
        }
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
    /// unresolved one. Returns the previous known code, if any.
    #[inline]
    pub(crate) fn set(&mut self, seq: u64, code: Option<u32>) -> Option<u32> {
        debug_assert!(code.is_none_or(|c| c < UNKNOWN), "a code, not a sentinel");
        self.put(seq, code.unwrap_or(NONE))
    }

    /// Marks `seq`'s latest value unresolved (the index file loader).
    pub(crate) fn set_unknown(&mut self, seq: u64) -> Option<u32> {
        self.put(seq, UNKNOWN)
    }

    fn put(&mut self, seq: u64, new: u32) -> Option<u32> {
        let (page, i) = Self::slot(seq);
        if new == NONE && !self.pages.contains_key(&page) {
            return None;
        }
        self.hold(new);
        let width = self.width;
        let slots = self.pages.entry(page).or_insert_with(|| Page::new(width));
        let old = slots.get(i);
        let known = |c: u32| c != NONE && c != UNKNOWN;
        match (known(old), known(new)) {
            (false, true) => self.rows += 1,
            (true, false) => self.rows -= 1,
            _ => {}
        }
        slots.set(i, new);
        known(old).then_some(old)
    }

    /// Sets the code of each row of `rows` (each without a value yet) to `code`: the index
    /// file's inversion, by container: a page lookup and a width dispatch per page of rows,
    /// the container's own iteration inside it, instead of a lookup per row.
    pub(crate) fn fill(&mut self, code: u32, rows: &PBitmap) {
        debug_assert!(code < UNKNOWN, "a code, not a sentinel");
        self.hold(code);
        let width = self.width;
        const PAGES: u32 = (1 << 16) / PAGE as u32;
        for (hi, c) in rows.containers() {
            for sub in 0..PAGES {
                let lo = sub * PAGE as u32;
                let span = lo..lo + PAGE as u32;
                let n = c.range_cardinality(span.clone());
                if n == 0 {
                    continue;
                }
                let page = (hi << 16) / PAGE as u64 + u64::from(sub);
                let row = self.pages.entry(page).or_insert_with(|| Page::new(width));
                let at = |v: u32| (v - lo) as usize;
                match row {
                    Page::W8(p) => {
                        let v = u8::try_from(code).expect("a code of the width");
                        c.range(span).for_each(|x| {
                            debug_assert_eq!(p[at(x)], u8::MAX, "a row without a value yet");
                            p[at(x)] = v;
                        });
                    }
                    Page::W16(p) => {
                        let v = u16::try_from(code).expect("a code of the width");
                        c.range(span).for_each(|x| {
                            debug_assert_eq!(p[at(x)], u16::MAX, "a row without a value yet");
                            p[at(x)] = v;
                        });
                    }
                    Page::W32(p) => c.range(span).for_each(|x| {
                        debug_assert_eq!(p[at(x)], NONE, "a row without a value yet");
                        p[at(x)] = code;
                    }),
                }
                self.rows += n;
            }
        }
    }

    /// Rows with a known latest value.
    pub fn rows(&self) -> u64 {
        self.rows
    }

    /// Heap bytes: the pages and the page map (about 32 bytes per entry).
    pub(crate) fn heap_bytes(&self) -> usize {
        self.pages.len() * (PAGE * self.width.bytes() + 32)
    }

    /// **Test support**: byte width of each stored slot (`1`, `2`, or `4`).
    #[cfg(feature = "testing")]
    pub fn width_bytes(&self) -> usize {
        self.width.bytes()
    }

    /// **Test support**: visits every `(seq, code)` with a known latest value.
    #[cfg(all(feature = "testing", not(loom)))]
    pub(crate) fn for_each_known(&self, mut f: impl FnMut(u64, u32)) {
        for (&page_no, page) in &self.pages {
            let base = page_no * PAGE as u64;
            for i in 0..PAGE {
                let c = page.get(i);
                if c != NONE && c != UNKNOWN {
                    f(base + i as u64, c);
                }
            }
        }
    }

    /// **Test support**: one past the last row of the highest page (0 with no
    /// page), a bound for walking every row the table may hold.
    #[cfg(feature = "testing")]
    pub(crate) fn page_bound(&self) -> u64 {
        self.pages
            .keys()
            .next_back()
            .map_or(0, |page| (page + 1) * PAGE as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bitmap(rows: impl IntoIterator<Item = u64>) -> PBitmap {
        let mut b = PBitmap::new();
        for r in rows {
            b.insert(r);
        }
        b
    }

    /// Reclaiming unused codes frees their strings and hash entries and reuses the lowest free
    /// codes first so `LatestValues` stays at `W8` under unbounded distinct-value churn.
    #[test]
    fn value_codes_reclaim_and_reuse_lowest_free_codes() {
        let mut codes = ValueCodes::new(100);
        let mut latest = LatestValues::default();
        let mut live: Vec<(u64, u32)> = Vec::new();

        for step in 0..1_500_u64 {
            if live.len() == 80 {
                let (seq, old) = live.remove(0);
                assert_eq!(latest.set(seq, None), Some(old));
                assert!(codes.release_ref(old));
                codes.reclaim_if_unused(old);
            }
            let val = Value::from(format!("churned-value-{step:06}").as_str());
            let code = codes.try_intern(&val).expect("below live limit 100");
            assert!(code < 80, "reused lowest codes below 80, got {code}");
            codes.retain(code);
            let seq = step % 200;
            if let Some(displaced) = latest.set(seq, Some(code)) {
                // Keep `live` in sync if `seq` was overwritten.
                if let Some(pos) = live.iter().position(|(s, _)| *s == seq) {
                    let (_, prev) = live.remove(pos);
                    assert_eq!(prev, displaced);
                    if codes.release_ref(displaced) {
                        codes.reclaim_if_unused(displaced);
                    }
                }
            }
            live.push((seq, code));
        }

        assert_eq!(latest.width, Width::W8);
        assert!(codes.live_len() <= 80);

        for (seq, code) in live.drain(..) {
            assert_eq!(latest.set(seq, None), Some(code));
            assert!(codes.release_ref(code));
            codes.reclaim_if_unused(code);
        }
        assert_eq!(codes.live_len(), 0);
        assert_eq!(codes.string_bytes, 0);
        assert!(codes.by_hash.is_empty());
    }

    /// The fill by container sets exactly its rows, across pages, containers and widths, and
    /// leaves every other row as it was.
    #[test]
    fn fill_sets_its_rows_at_every_width() {
        for codes in [[3_u32, 7, 9], [3, 300, 9], [3, 300, 70_000]] {
            let mut l = LatestValues::default();
            let mut want: BTreeMap<u64, u32> = BTreeMap::new();
            l.set(4_095, Some(1));
            want.insert(4_095, 1);
            // Disjoint row sets: page edges, a container edge, a dense run, a far chunk.
            let sets: [Vec<u64>; 3] = [
                vec![0, 4_094, 4_096, 65_535, 65_536, 3 << 32],
                (100_000..120_000).filter(|r| r % 7 != 0).collect(),
                (100_000..120_000)
                    .filter(|r| r % 7 == 0)
                    .chain([(5 << 16) + 4_095])
                    .collect(),
            ];
            for (code, rows) in codes.iter().zip(&sets) {
                l.fill(*code, &bitmap(rows.iter().copied()));
                for r in rows {
                    want.insert(*r, *code);
                }
            }
            assert_eq!(l.rows(), want.len() as u64, "{codes:?}");
            for probe in [
                0, 1, 4_093, 4_094, 4_095, 4_096, 4_097, 65_535, 65_536, 65_537,
            ]
            .into_iter()
            .chain(99_990..120_010)
            .chain([(5 << 16) + 4_094, (5 << 16) + 4_095, 3 << 32, (3 << 32) + 1])
            {
                assert_eq!(
                    l.get(probe),
                    want.get(&probe).copied(),
                    "{codes:?} row {probe}"
                );
            }
        }
    }

    /// Every row's code through the widths: set, cleared, unresolved and filled rows keep their
    /// codes and sentinels across both widenings, and `rows` counts the known ones.
    #[test]
    fn latest_values_keep_codes_and_sentinels_across_widenings() {
        let mut l = LatestValues::default();
        let mut want: BTreeMap<u64, Option<u32>> = BTreeMap::new();
        let unknown = [7_u64, 9_000];
        for seq in 0..10_000_u64 {
            let code = u32::try_from(seq % 200).unwrap();
            l.set(seq, Some(code));
            want.insert(seq, Some(code));
        }
        l.set(5, None);
        want.insert(5, None);
        for &u in &unknown {
            l.set_unknown(u);
            want.insert(u, None);
        }
        l.fill(17, &bitmap((20_000..20_100).step_by(3)));
        for seq in (20_000..20_100).step_by(3) {
            want.insert(seq, Some(17));
        }
        assert_eq!(l.width, Width::W8);
        let narrow = l.heap_bytes();
        l.set(40_000, Some(254));
        want.insert(40_000, Some(254));
        assert_eq!(l.width, Width::W16);
        assert!(l.heap_bytes() > narrow);
        l.set(1, Some(70_000));
        want.insert(1, Some(70_000));
        assert_eq!(l.width, Width::W32);
        for (&seq, &code) in &want {
            assert_eq!(l.get(seq), code, "row {seq}");
        }
        for &u in &unknown {
            assert!(l.is_unknown(u));
        }
        assert!(!l.is_unknown(5));
        assert_eq!(l.get(123_456), None);
        let known = want.values().filter(|c| c.is_some()).count() as u64;
        assert_eq!(l.rows(), known);
        // An unresolved row resolves to a code, then clears.
        l.set(7, Some(3));
        assert_eq!((l.get(7), l.rows()), (Some(3), known + 1));
        l.set(7, None);
        assert_eq!((l.get(7), l.rows()), (None, known));
    }

    /// The widths' bounds: 253 fits one byte, 254 needs two; 65 533 fits two, 65 534 needs
    /// four.
    #[test]
    fn a_width_holds_its_codes_below_its_sentinels() {
        assert_eq!(Width::of(253), Width::W8);
        assert_eq!(Width::of(254), Width::W16);
        assert_eq!(Width::of(65_533), Width::W16);
        assert_eq!(Width::of(65_534), Width::W32);
        assert_eq!(Width::of(NONE), Width::W8);
        assert_eq!(Width::of(UNKNOWN), Width::W8);
        for (code, width) in [
            (253, Width::W8),
            (65_533, Width::W16),
            (UNKNOWN - 1, Width::W32),
        ] {
            let mut p = Page::new(width);
            p.set(0, code);
            p.set(1, UNKNOWN);
            assert_eq!((p.get(0), p.get(1), p.get(2)), (code, UNKNOWN, NONE));
        }
    }
}
