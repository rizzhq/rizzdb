//! `TrackedVec`-backed flat token tape for structured JSON traversal, canonical normalization,
//! containment (`@>`), key lookup (`?`), and batch shredding (`docs/internals/indexes-and-segments.md`, `ADR-0113`).
//!
//! Each JSON token occupies one compact [`TapeNode`] (12 bytes) inside a single contiguous
//! [`TrackedVec<TapeNode>`] referencing byte slices of the input `&str` — avoiding per-node
//! `BTreeMap`/`String` heap allocations (`10–20x` DOM amplification) while keeping 100% of
//! transient memory bounded by `QueryMemoryPool` / `MemoryManager`.

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use alloc::borrow::Cow;
use alloc::sync::Arc;

use crate::ctx::{Resources, SharedResources, Unmetered};
use crate::error::Result;
use crate::memory::{MemoryClass, MemoryManager, TrackedVec};

use super::parser::{
    MAX_JSON_NESTING_DEPTH, RawJsonStr, Scanner, invalid_json, is_already_canonical_json,
    number_as_f64, number_as_i64, write_canonical_number, write_json_str,
};

/// One compact token in a [`JsonTape`] (12 bytes; no heap pointers).
///
/// Container nodes (`Array` and `Object`) record `end_idx` (the exclusive tape index of the last
/// descendant), allowing `O(1)` subtree skipping during traversal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TapeNode {
    /// JSON `null`.
    Null,
    /// JSON boolean (`true` or `false`).
    Bool(bool),
    /// Verbatim RFC 8259 number slice `&input[start..start + len]`.
    Number {
        /// Byte offset in the input `&str`.
        start: u32,
        /// Byte length of the number lexeme.
        len: u32,
    },
    /// Raw interior bytes of a JSON string `&input[start..start + len]` (excluding quotes).
    Str {
        /// Byte offset of the first interior byte in the input `&str`.
        start: u32,
        /// Byte length of the interior slice.
        len: u32,
        /// Whether the interior contains any backslash escape sequence.
        escaped: bool,
    },
    /// JSON array spanning tape indices `(self_idx + 1)..end_idx`.
    Array {
        /// Exclusive tape index past the last element's subtree.
        end_idx: u32,
        /// Number of direct elements.
        count: u32,
    },
    /// JSON object spanning tape indices `(self_idx + 1)..end_idx` as alternating `(Str, Value)`
    /// subtrees.
    Object {
        /// Exclusive tape index past the last member's value subtree.
        end_idx: u32,
        /// Number of `(key, value)` members in source order.
        count: u32,
    },
}

/// Flat token tape backed by [`TrackedVec<TapeNode>`] borrowing raw slices from `input`.
#[derive(Debug)]
pub struct JsonTape<'a> {
    input: &'a str,
    nodes: TrackedVec<TapeNode>,
}

impl<'a> JsonTape<'a> {
    /// Parses `input` into a flat tape without external memory tracking (for library callers that
    /// do not hold a `SharedResources` handle).
    ///
    /// # Errors
    ///
    /// Returns [`crate::Error::InvalidJson`] if `input` is not valid RFC 8259 JSON or exceeds
    /// `u32::MAX` bytes / `MAX_JSON_NESTING_DEPTH` nesting.
    pub fn parse(input: &'a str) -> Result<Self> {
        Self::parse_tracked(input, SharedResources::default())
    }

    /// Parses `input` into a [`TrackedVec`]-backed flat tape accounted against `resources`
    /// (`QueryMemoryPool` / `MemoryManager`).
    ///
    /// # Errors
    ///
    /// Returns [`crate::Error::InvalidJson`] on malformed JSON or
    /// [`crate::Error::MemoryBudgetExceeded`] if the tape exceeds the query memory budget.
    pub fn parse_tracked(input: &'a str, resources: SharedResources) -> Result<Self> {
        let cancel_rc = resources.clone();
        let cap = estimate_initial_nodes(input.len());
        let nodes = TrackedVec::try_with_capacity_query(cap, resources)?;
        Self::parse_into(input, nodes, cancel_rc.get())
    }

    /// Parses `input` into a [`TrackedVec`]-backed flat tape accounted directly against `manager`
    /// under `class`.
    ///
    /// # Errors
    ///
    /// Returns [`crate::Error::InvalidJson`] on malformed JSON or
    /// [`crate::Error::MemoryBudgetExceeded`] if the tape exceeds `manager`'s budget.
    pub fn parse_with_manager(
        input: &'a str,
        manager: Arc<MemoryManager>,
        class: MemoryClass,
    ) -> Result<Self> {
        let cap = estimate_initial_nodes(input.len());
        let nodes = TrackedVec::try_with_capacity(cap, manager, class)?;
        Self::parse_into(input, nodes, &Unmetered { micros: 0 })
    }

    fn parse_into(
        input: &'a str,
        mut nodes: TrackedVec<TapeNode>,
        cancel_rc: &dyn Resources,
    ) -> Result<Self> {
        if u32::try_from(input.len()).is_err() {
            return Err(invalid_json("JSON input exceeds 4 GiB tape offset limit"));
        }
        let mut sc = Scanner::new(input);
        parse_value_into_tape(&mut sc, &mut nodes, cancel_rc)?;
        sc.skip_ws();
        if sc.pos != sc.bytes.len() {
            return Err(invalid_json("trailing characters after JSON value"));
        }
        Ok(Self { input, nodes })
    }

    /// Returns a cursor pointing to the root value of the tape.
    #[inline]
    #[must_use]
    pub fn root(&self) -> TapeValue<'_, 'a> {
        TapeValue { tape: self, idx: 0 }
    }

    /// Number of [`TapeNode`] entries stored in this tape.
    #[inline]
    #[must_use]
    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    /// Heap bytes currently allocated by the underlying [`TrackedVec<TapeNode>`].
    #[inline]
    #[must_use]
    pub fn allocated_bytes(&self) -> usize {
        self.nodes.allocated_bytes()
    }

    /// Emits canonical compact JSON (sorted, deduplicated object keys with last-wins semantics,
    /// canonical string escaping, verbatim RFC 8259 numbers — 100% parity with `serde_json` under
    /// `arbitrary_precision`).
    #[must_use]
    pub fn to_canonical_string(&self) -> String {
        let mut out = String::with_capacity(self.input.len());
        self.root().write_canonical(&mut out);
        out
    }

    #[inline]
    fn node(&self, idx: usize) -> TapeNode {
        self.nodes[idx]
    }

    #[inline]
    fn next_sibling(&self, idx: usize) -> usize {
        match self.nodes[idx] {
            TapeNode::Array { end_idx, .. } | TapeNode::Object { end_idx, .. } => end_idx as usize,
            TapeNode::Null | TapeNode::Bool(_) | TapeNode::Number { .. } | TapeNode::Str { .. } => {
                idx + 1
            }
        }
    }

    #[inline]
    fn slice(&self, start: u32, len: u32) -> &'a str {
        let s = start as usize;
        &self.input[s..s + (len as usize)]
    }
}

#[inline]
fn estimate_initial_nodes(input_len: usize) -> usize {
    // Typical JSON averages ~6–10 bytes per token; pre-size conservatively to avoid reallocation
    // churn while keeping initial reservation small (~1.5x input bytes for dense arrays).
    (input_len / 8).clamp(4, 16_384)
}

#[derive(Clone, Copy)]
struct OpenContainer {
    node_idx: usize,
    is_object: bool,
    count: u32,
}

fn parse_value_into_tape(
    sc: &mut Scanner<'_>,
    nodes: &mut TrackedVec<TapeNode>,
    cancel_rc: &dyn Resources,
) -> Result<()> {
    let mut stack = [OpenContainer {
        node_idx: 0,
        is_object: false,
        count: 0,
    }; MAX_JSON_NESTING_DEPTH];
    let mut depth = 0usize;
    let mut tokens = 0u64;

    sc.skip_ws();
    let push_scalar_or_open = |sc: &mut Scanner<'_>,
                               nodes: &mut TrackedVec<TapeNode>,
                               stack: &mut [OpenContainer; MAX_JSON_NESTING_DEPTH],
                               depth: &mut usize,
                               tokens: &mut u64|
     -> Result<bool> {
        poll_cancel(cancel_rc, tokens)?;
        let first = sc
            .peek()
            .ok_or_else(|| invalid_json("unexpected end of JSON input"))?;
        match first {
            b'n' => {
                if sc.bytes.get(sc.pos..sc.pos + 4) != Some(b"null") {
                    return Err(invalid_json("expected 'null'"));
                }
                sc.pos += 4;
                nodes.try_push(TapeNode::Null)?;
                Ok(false)
            }
            b't' => {
                if sc.bytes.get(sc.pos..sc.pos + 4) != Some(b"true") {
                    return Err(invalid_json("expected 'true'"));
                }
                sc.pos += 4;
                nodes.try_push(TapeNode::Bool(true))?;
                Ok(false)
            }
            b'f' => {
                if sc.bytes.get(sc.pos..sc.pos + 5) != Some(b"false") {
                    return Err(invalid_json("expected 'false'"));
                }
                sc.pos += 5;
                nodes.try_push(TapeNode::Bool(false))?;
                Ok(false)
            }
            b'"' => {
                let start = (sc.pos + 1) as u32;
                let s = sc.scan_string()?;
                nodes.try_push(TapeNode::Str {
                    start,
                    len: s.raw.len() as u32,
                    escaped: s.escaped,
                })?;
                Ok(false)
            }
            b'-' | b'0'..=b'9' => {
                let start = sc.pos as u32;
                let num = sc.scan_number()?;
                nodes.try_push(TapeNode::Number {
                    start,
                    len: num.len() as u32,
                })?;
                Ok(false)
            }
            b'[' | b'{' => {
                if *depth >= MAX_JSON_NESTING_DEPTH {
                    return Err(invalid_json("recursion limit exceeded"));
                }
                let is_object = first == b'{';
                let node_idx = nodes.len();
                let placeholder = if is_object {
                    TapeNode::Object {
                        end_idx: 0,
                        count: 0,
                    }
                } else {
                    TapeNode::Array {
                        end_idx: 0,
                        count: 0,
                    }
                };
                nodes.try_push(placeholder)?;
                stack[*depth] = OpenContainer {
                    node_idx,
                    is_object,
                    count: 0,
                };
                *depth += 1;
                sc.pos += 1;
                Ok(true)
            }
            _ => Err(invalid_json(format!(
                "unexpected byte 0x{first:02x} in JSON value"
            ))),
        }
    };

    let mut expect_first = push_scalar_or_open(sc, nodes, &mut stack, &mut depth, &mut tokens)?;
    while depth > 0 {
        poll_cancel(cancel_rc, &mut tokens)?;
        sc.skip_ws();
        let top = stack[depth - 1];
        let next = sc
            .peek()
            .ok_or_else(|| invalid_json("unterminated JSON container"))?;

        if expect_first {
            if (!top.is_object && next == b']') || (top.is_object && next == b'}') {
                sc.pos += 1;
                let end_idx = u32::try_from(nodes.len())
                    .map_err(|_| invalid_json("JSON tape exceeds u32 node limit"))?;
                nodes.as_mut_slice()[top.node_idx] = if top.is_object {
                    TapeNode::Object {
                        end_idx,
                        count: top.count,
                    }
                } else {
                    TapeNode::Array {
                        end_idx,
                        count: top.count,
                    }
                };
                depth -= 1;
                expect_first = false;
                continue;
            }
            if top.is_object {
                let k_start = (sc.pos + 1) as u32;
                let key = sc.scan_string()?;
                nodes.try_push(TapeNode::Str {
                    start: k_start,
                    len: key.raw.len() as u32,
                    escaped: key.escaped,
                })?;
                sc.skip_ws();
                if sc.peek() != Some(b':') {
                    return Err(invalid_json("expected ':' after object key"));
                }
                sc.pos += 1;
                sc.skip_ws();
            }
            stack[depth - 1].count = stack[depth - 1]
                .count
                .checked_add(1)
                .ok_or_else(|| invalid_json("JSON container exceeds u32 member limit"))?;
            expect_first = push_scalar_or_open(sc, nodes, &mut stack, &mut depth, &mut tokens)?;
        } else {
            match next {
                b',' => {
                    sc.pos += 1;
                    sc.skip_ws();
                    if top.is_object {
                        let k_start = (sc.pos + 1) as u32;
                        let key = sc.scan_string()?;
                        nodes.try_push(TapeNode::Str {
                            start: k_start,
                            len: key.raw.len() as u32,
                            escaped: key.escaped,
                        })?;
                        sc.skip_ws();
                        if sc.peek() != Some(b':') {
                            return Err(invalid_json("expected ':' after object key"));
                        }
                        sc.pos += 1;
                        sc.skip_ws();
                    }
                    stack[depth - 1].count = stack[depth - 1]
                        .count
                        .checked_add(1)
                        .ok_or_else(|| invalid_json("JSON container exceeds u32 member limit"))?;
                    expect_first =
                        push_scalar_or_open(sc, nodes, &mut stack, &mut depth, &mut tokens)?;
                }
                b']' if !top.is_object => {
                    sc.pos += 1;
                    let end_idx = u32::try_from(nodes.len())
                        .map_err(|_| invalid_json("JSON tape exceeds u32 node limit"))?;
                    nodes.as_mut_slice()[top.node_idx] = TapeNode::Array {
                        end_idx,
                        count: top.count,
                    };
                    depth -= 1;
                    expect_first = false;
                }
                b'}' if top.is_object => {
                    sc.pos += 1;
                    let end_idx = u32::try_from(nodes.len())
                        .map_err(|_| invalid_json("JSON tape exceeds u32 node limit"))?;
                    nodes.as_mut_slice()[top.node_idx] = TapeNode::Object {
                        end_idx,
                        count: top.count,
                    };
                    depth -= 1;
                    expect_first = false;
                }
                _ => return Err(invalid_json("expected ',' or closing delimiter")),
            }
        }
    }
    Ok(())
}

/// Borrowed cursor into one value inside a [`JsonTape`].
#[derive(Clone, Copy, Debug)]
pub struct TapeValue<'t, 'a> {
    tape: &'t JsonTape<'a>,
    idx: usize,
}

/// Polls cooperative cancellation every 256 comparisons (including comparison 0 so an
/// already-cancelled `Resources` handle aborts immediately even on small operands).
#[inline]
pub(crate) fn poll_cancel(rc: &dyn Resources, comparisons: &mut u64) -> Result<()> {
    let prev = *comparisons;
    *comparisons = prev.wrapping_add(1);
    if (prev & 0xff) == 0 {
        rc.check_cancel()?;
    }
    Ok(())
}

impl<'t, 'a> TapeValue<'t, 'a> {
    /// Underlying [`TapeNode`] at this cursor.
    #[inline]
    #[must_use]
    pub fn node(self) -> TapeNode {
        self.tape.node(self.idx)
    }

    /// Returns `true` if this value is JSON `null`.
    #[inline]
    #[must_use]
    pub fn is_null(self) -> bool {
        matches!(self.node(), TapeNode::Null)
    }

    /// Returns `true` if this value is a JSON object.
    #[inline]
    #[must_use]
    pub fn is_object(self) -> bool {
        matches!(self.node(), TapeNode::Object { .. })
    }

    /// Returns `true` if this value is a JSON array.
    #[inline]
    #[must_use]
    pub fn is_array(self) -> bool {
        matches!(self.node(), TapeNode::Array { .. })
    }

    /// Returns the boolean value if this node is a JSON boolean.
    #[inline]
    #[must_use]
    pub fn as_bool(self) -> Option<bool> {
        match self.node() {
            TapeNode::Bool(b) => Some(b),
            _ => None,
        }
    }

    /// Returns the verbatim RFC 8259 number slice if this node is a JSON number.
    #[inline]
    #[must_use]
    pub fn as_number_str(self) -> Option<&'a str> {
        match self.node() {
            TapeNode::Number { start, len } => Some(self.tape.slice(start, len)),
            _ => None,
        }
    }

    /// Parses this JSON number as an exact `i64` (returns `None` for non-numbers or non-integers).
    #[inline]
    #[must_use]
    pub fn as_i64(self) -> Option<i64> {
        self.as_number_str().and_then(number_as_i64)
    }

    /// Parses this JSON number as a finite `f64`.
    #[inline]
    #[must_use]
    pub fn as_f64(self) -> Option<f64> {
        self.as_number_str().and_then(number_as_f64)
    }

    /// Returns the unescaped UTF-8 string if this node is a JSON string, borrowing zero-copy when
    /// no escapes are present.
    #[must_use]
    pub fn as_str(self) -> Option<Cow<'a, str>> {
        match self.node() {
            TapeNode::Str {
                start,
                len,
                escaped,
            } => RawJsonStr {
                raw: self.tape.slice(start, len),
                escaped,
            }
            .unescape()
            .ok(),
            _ => None,
        }
    }

    /// Iterates direct elements of a JSON array (empty iterator for non-arrays).
    #[must_use]
    pub fn array_iter(self) -> TapeArrayIter<'t, 'a> {
        match self.node() {
            TapeNode::Array { end_idx, .. } => TapeArrayIter {
                tape: self.tape,
                cur: self.idx + 1,
                end: end_idx as usize,
            },
            _ => TapeArrayIter {
                tape: self.tape,
                cur: 0,
                end: 0,
            },
        }
    }

    /// Iterates `(key, value)` members of a JSON object in tape order (empty iterator for
    /// non-objects).
    #[must_use]
    pub fn object_iter(self) -> TapeObjectIter<'t, 'a> {
        match self.node() {
            TapeNode::Object { end_idx, .. } => TapeObjectIter {
                tape: self.tape,
                cur: self.idx + 1,
                end: end_idx as usize,
            },
            _ => TapeObjectIter {
                tape: self.tape,
                cur: 0,
                end: 0,
            },
        }
    }

    /// Computes the maximum container nesting depth of this subtree (`0` for scalars, `1` for an
    /// empty or flat array/object, `d` for `d` nested containers).
    #[must_use]
    pub fn max_depth(self) -> usize {
        let nodes = self.tape.nodes.as_slice();
        let end = match self.node() {
            TapeNode::Array { end_idx, .. } | TapeNode::Object { end_idx, .. } => {
                (end_idx as usize).min(nodes.len())
            }
            _ => return 0,
        };
        let mut ends = [0usize; MAX_JSON_NESTING_DEPTH];
        let mut depth = 0usize;
        let mut max_d = 0usize;
        let mut i = self.idx;
        while i < end {
            while depth > 0 && i == ends[depth - 1] {
                depth -= 1;
            }
            if let TapeNode::Array { end_idx, .. } | TapeNode::Object { end_idx, .. } = nodes[i] {
                if depth >= MAX_JSON_NESTING_DEPTH {
                    return MAX_JSON_NESTING_DEPTH + 1;
                }
                ends[depth] = end_idx as usize;
                depth += 1;
                if depth > max_d {
                    max_d = depth;
                }
            }
            i += 1;
        }
        max_d
    }

    /// Looks up exact key `target` inside a JSON object, keeping the **last** matching entry on
    /// duplicate keys (`O(1)` subtree skip per non-matching sibling).
    #[must_use]
    pub fn get_key(self, target: &str) -> Option<Self> {
        self.get_key_cancellable(target, &Unmetered { micros: 0 }, &mut 0)
            .unwrap_or(None)
    }

    /// Like [`Self::get_key`], polling cooperative cancellation every 256 comparisons.
    ///
    /// # Errors
    ///
    /// Propagates cancellation errors from `rc.check_cancel()`.
    pub(crate) fn get_key_cancellable(
        self,
        target: &str,
        rc: &dyn Resources,
        comparisons: &mut u64,
    ) -> Result<Option<Self>> {
        poll_cancel(rc, comparisons)?;
        let mut found = None;
        for (raw_k, v) in self.object_iter() {
            poll_cancel(rc, comparisons)?;
            if raw_k.eq_unescaped(target).unwrap_or(false) {
                found = Some(v);
            }
        }
        Ok(found)
    }

    /// Walks a dot-separated path (stripping at most one leading `"$."`) using `O(1)` subtree
    /// jumps on the flat tape.
    #[must_use]
    pub fn get_path(self, path: &str) -> Option<Self> {
        let p = path.strip_prefix("$.").unwrap_or(path);
        if p.is_empty() {
            return None;
        }
        let mut cur = self;
        for seg in p.split('.') {
            if seg.is_empty() {
                return None;
            }
            cur = cur.get_key(seg)?;
        }
        Some(cur)
    }

    /// Extracts array element `idx` (0-based; negative counts from the end).
    #[must_use]
    pub fn get_index(self, idx: i64) -> Option<Self> {
        let TapeNode::Array { count, .. } = self.node() else {
            return None;
        };
        let len = i64::from(count);
        let pos = if idx < 0 { len.checked_add(idx)? } else { idx };
        if pos < 0 || pos >= len {
            return None;
        }
        self.array_iter().nth(usize::try_from(pos).ok()?)
    }

    /// Returns the PostgreSQL `jsonb_typeof` / `json_typeof` type name.
    #[inline]
    #[must_use]
    pub fn type_name(self) -> &'static str {
        match self.node() {
            TapeNode::Null => "null",
            TapeNode::Bool(_) => "boolean",
            TapeNode::Number { .. } => "number",
            TapeNode::Str { .. } => "string",
            TapeNode::Array { .. } => "array",
            TapeNode::Object { .. } => "object",
        }
    }

    /// Returns the number of elements if this value is a JSON array.
    #[inline]
    #[must_use]
    pub fn array_len(self) -> Option<u32> {
        match self.node() {
            TapeNode::Array { count, .. } => Some(count),
            _ => None,
        }
    }

    /// Serializes this subtree as canonical compact JSON.
    #[must_use]
    pub fn to_canonical_string(self) -> String {
        let mut out = String::new();
        self.write_canonical(&mut out);
        out
    }

    /// Converts this value to text following PostgreSQL `->>` / `#>>` / `jsonb_array_elements_text`
    /// semantics: JSON `null` -> `None` (SQL `NULL`), JSON string -> unescaped string, all other
    /// values -> canonical JSON text.
    #[must_use]
    pub fn to_text_value(self) -> Option<String> {
        match self.node() {
            TapeNode::Null => None,
            TapeNode::Str { .. } => self.as_str().map(Cow::into_owned),
            _ => Some(self.to_canonical_string()),
        }
    }

    /// Metered, cooperatively cancellable variant of [`Self::to_text_value`].
    ///
    /// # Errors
    ///
    /// Propagates reservation and cancellation refusals from `scratch`.
    pub(crate) fn to_text_value_metered(
        self,
        scratch: &mut crate::ctx::Reservation<'_>,
        comparisons: &mut u64,
    ) -> Result<Option<String>> {
        poll_cancel(scratch.resources(), comparisons)?;
        match self.node() {
            TapeNode::Null => Ok(None),
            TapeNode::Str { .. } => Ok(self.as_str().map(Cow::into_owned)),
            _ => {
                let mut buf = String::new();
                self.write_canonical_metered(&mut buf, scratch, comparisons)?;
                Ok(Some(buf))
            }
        }
    }

    /// JSONB `?` operator: returns `true` if this object has key `key`, this array contains string
    /// element `key`, or this value is a top-level JSON string scalar equal to `key`.
    #[must_use]
    pub fn has_key(self, key: &str) -> bool {
        self.has_key_cancellable(key, &Unmetered { micros: 0 }, &mut 0)
            .unwrap_or(false)
    }

    /// Like [`Self::has_key`], polling cooperative cancellation every 256 comparisons.
    ///
    /// # Errors
    ///
    /// Propagates cancellation errors from `rc.check_cancel()`.
    pub(crate) fn has_key_cancellable(
        self,
        key: &str,
        rc: &dyn Resources,
        comparisons: &mut u64,
    ) -> Result<bool> {
        match self.node() {
            TapeNode::Object { .. } => {
                Ok(self.get_key_cancellable(key, rc, comparisons)?.is_some())
            }
            TapeNode::Array { .. } => {
                poll_cancel(rc, comparisons)?;
                for elem in self.array_iter() {
                    poll_cancel(rc, comparisons)?;
                    if elem.as_str().is_some_and(|s| s == key) {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            TapeNode::Str { .. } => {
                poll_cancel(rc, comparisons)?;
                Ok(self.as_str().is_some_and(|s| s == key))
            }
            _ => {
                poll_cancel(rc, comparisons)?;
                Ok(false)
            }
        }
    }

    /// JSONB `@>` containment operator: returns `true` if `self` contains `needle` under
    /// PostgreSQL `JsonbDeepContains` semantics (top-level arrays may contain top-level scalars,
    /// while nested container types must match strictly and numbers compare as exact decimals).
    #[must_use]
    pub fn contains(self, needle: TapeValue<'_, '_>) -> bool {
        self.contains_cancellable(needle, &Unmetered { micros: 0 })
            .unwrap_or(false)
    }

    /// Like [`Self::contains`], polling `rc.check_cancel()` every 256 comparisons so deeply
    /// nested arrays or wide objects respond promptly to cooperative cancellation.
    ///
    /// # Errors
    ///
    /// Propagates cancellation errors from `rc.check_cancel()`.
    pub fn contains_cancellable(
        self,
        needle: TapeValue<'_, '_>,
        rc: &dyn Resources,
    ) -> Result<bool> {
        let mut comparisons = 0u64;
        match (self.node(), needle.node()) {
            (TapeNode::Object { .. }, TapeNode::Object { .. }) => {
                self.contains_nested_cancellable(needle, rc, &mut comparisons)
            }
            (TapeNode::Array { .. }, TapeNode::Array { .. }) => {
                self.contains_nested_cancellable(needle, rc, &mut comparisons)
            }
            (
                TapeNode::Array { .. },
                TapeNode::Null | TapeNode::Bool(_) | TapeNode::Number { .. } | TapeNode::Str { .. },
            ) => {
                poll_cancel(rc, &mut comparisons)?;
                for he in self.array_iter() {
                    if he.contains_nested_cancellable(needle, rc, &mut comparisons)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            (
                TapeNode::Null | TapeNode::Bool(_) | TapeNode::Number { .. } | TapeNode::Str { .. },
                TapeNode::Null | TapeNode::Bool(_) | TapeNode::Number { .. } | TapeNode::Str { .. },
            ) => self.contains_nested_cancellable(needle, rc, &mut comparisons),
            _ => {
                rc.check_cancel()?;
                Ok(false)
            }
        }
    }

    // recursion-bounded: TapeValue comes from parse_tape which enforces MAX_JSON_NESTING_DEPTH
    fn contains_nested_cancellable(
        self,
        needle: TapeValue<'_, '_>,
        rc: &dyn Resources,
        comparisons: &mut u64,
    ) -> Result<bool> {
        poll_cancel(rc, comparisons)?;
        match (self.node(), needle.node()) {
            (TapeNode::Null, TapeNode::Null) => Ok(true),
            (TapeNode::Bool(a), TapeNode::Bool(b)) => Ok(a == b),
            (TapeNode::Number { .. }, TapeNode::Number { .. }) => {
                match (self.as_number_str(), needle.as_number_str()) {
                    (Some(a), Some(b)) => Ok(json_numbers_equal(a, b)),
                    _ => Ok(false),
                }
            }
            (TapeNode::Str { .. }, TapeNode::Str { .. }) => Ok(self.as_str() == needle.as_str()),
            (TapeNode::Object { .. }, TapeNode::Object { .. }) => {
                for (nk, nv) in needle.object_iter() {
                    let Ok(k) = nk.unescape() else {
                        return Ok(false);
                    };
                    let Some(hv) = self.get_key_cancellable(k.as_ref(), rc, comparisons)? else {
                        return Ok(false);
                    };
                    if !hv.contains_nested_cancellable(nv, rc, comparisons)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            (TapeNode::Array { .. }, TapeNode::Array { .. }) => {
                for ne in needle.array_iter() {
                    let mut matched = false;
                    for he in self.array_iter() {
                        if he.contains_nested_cancellable(ne, rc, comparisons)? {
                            matched = true;
                            break;
                        }
                    }
                    if !matched {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// Emits this subtree as compact canonical JSON (sorted unique object keys, last-wins on
    /// duplicates, canonical string escaping, verbatim RFC 8259 numbers).
    // recursion-bounded: TapeValue comes from parse_tape which enforces MAX_DEPTH
    pub fn write_canonical(self, out: &mut String) {
        match self.node() {
            TapeNode::Null => out.push_str("null"),
            TapeNode::Bool(true) => out.push_str("true"),
            TapeNode::Bool(false) => out.push_str("false"),
            TapeNode::Number { start, len } => {
                write_canonical_number(out, self.tape.slice(start, len));
            }
            TapeNode::Str {
                start,
                len,
                escaped,
            } => {
                let raw = self.tape.slice(start, len);
                if !escaped {
                    out.push('"');
                    out.push_str(raw);
                    out.push('"');
                } else if let Ok(dec) = (RawJsonStr { raw, escaped: true }).unescape() {
                    write_json_str(out, dec.as_ref());
                }
            }
            TapeNode::Array { .. } => {
                out.push('[');
                for (i, elem) in self.array_iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    elem.write_canonical(out);
                }
                out.push(']');
            }
            TapeNode::Object { count, .. } => {
                out.push('{');
                if count == 0 {
                    out.push('}');
                    return;
                }
                // Collect `(unescaped_key, position, value)` so keys are sorted in UTF-8 byte
                // order and duplicate keys keep their last value (matching `serde_json::Map`).
                let mut entries: Vec<(Cow<'a, str>, usize, TapeValue<'t, 'a>)> =
                    Vec::with_capacity(count as usize);
                for (pos, (raw_k, v)) in self.object_iter().enumerate() {
                    if let Ok(k) = raw_k.unescape() {
                        entries.push((k, pos, v));
                    }
                }
                let already_sorted_unique = entries.windows(2).all(|w| w[0].0 < w[1].0);
                if !already_sorted_unique {
                    entries.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
                }
                let mut first = true;
                for i in 0..entries.len() {
                    if i + 1 < entries.len() && entries[i].0 == entries[i + 1].0 {
                        continue;
                    }
                    if !first {
                        out.push(',');
                    }
                    first = false;
                    write_json_str(out, entries[i].0.as_ref());
                    out.push(':');
                    entries[i].2.write_canonical(out);
                }
                out.push('}');
            }
        }
    }

    /// Like [`Self::write_canonical`], charging temporary object-sorting buffers (`entries` and
    /// unescaped owned keys) against `scratch` and polling cooperative cancellation.
    // recursion-bounded: TapeValue comes from parse_tape which enforces MAX_DEPTH
    pub(crate) fn write_canonical_metered(
        self,
        out: &mut String,
        scratch: &mut crate::ctx::Reservation<'_>,
        comparisons: &mut u64,
    ) -> Result<()> {
        poll_cancel(scratch.resources(), comparisons)?;
        match self.node() {
            TapeNode::Null => out.push_str("null"),
            TapeNode::Bool(true) => out.push_str("true"),
            TapeNode::Bool(false) => out.push_str("false"),
            TapeNode::Number { start, len } => {
                write_canonical_number(out, self.tape.slice(start, len));
            }
            TapeNode::Str {
                start,
                len,
                escaped,
            } => {
                let raw = self.tape.slice(start, len);
                if !escaped {
                    out.push('"');
                    out.push_str(raw);
                    out.push('"');
                } else if let Ok(dec) = (RawJsonStr { raw, escaped: true }).unescape() {
                    write_json_str(out, dec.as_ref());
                }
            }
            TapeNode::Array { .. } => {
                out.push('[');
                for (i, elem) in self.array_iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    elem.write_canonical_metered(out, scratch, comparisons)?;
                }
                out.push(']');
            }
            TapeNode::Object { count, .. } => {
                out.push('{');
                if count == 0 {
                    out.push('}');
                    return Ok(());
                }
                let vec_bytes = (count as usize).saturating_mul(core::mem::size_of::<(
                    Cow<'a, str>,
                    usize,
                    TapeValue<'t, 'a>,
                )>());
                scratch.grow(vec_bytes)?;
                let mut held = vec_bytes;
                let mut entries: Vec<(Cow<'a, str>, usize, TapeValue<'t, 'a>)> =
                    Vec::with_capacity((count as usize).min(4096));
                for (pos, (raw_k, v)) in self.object_iter().enumerate() {
                    poll_cancel(scratch.resources(), comparisons)?;
                    if let Ok(k) = raw_k.unescape() {
                        if let Cow::Owned(ref s) = k {
                            scratch.grow(s.len())?;
                            held = held.saturating_add(s.len());
                        }
                        entries.push((k, pos, v));
                    }
                }
                let already_sorted_unique = entries.windows(2).all(|w| w[0].0 < w[1].0);
                if !already_sorted_unique {
                    entries.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
                }
                let mut first = true;
                for i in 0..entries.len() {
                    poll_cancel(scratch.resources(), comparisons)?;
                    if i + 1 < entries.len() && entries[i].0 == entries[i + 1].0 {
                        continue;
                    }
                    if !first {
                        out.push(',');
                    }
                    first = false;
                    write_json_str(out, entries[i].0.as_ref());
                    out.push(':');
                    entries[i]
                        .2
                        .write_canonical_metered(out, scratch, comparisons)?;
                }
                drop(entries);
                scratch.shrink(held);
                out.push('}');
            }
        }
        Ok(())
    }
}

/// Iterator over direct elements of a JSON array in a [`JsonTape`].
pub struct TapeArrayIter<'t, 'a> {
    tape: &'t JsonTape<'a>,
    cur: usize,
    end: usize,
}

impl<'t, 'a> Iterator for TapeArrayIter<'t, 'a> {
    type Item = TapeValue<'t, 'a>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.cur >= self.end {
            return None;
        }
        let item = TapeValue {
            tape: self.tape,
            idx: self.cur,
        };
        self.cur = self.tape.next_sibling(self.cur);
        Some(item)
    }
}

/// Iterator over `(raw_key, value)` members of a JSON object in a [`JsonTape`].
pub struct TapeObjectIter<'t, 'a> {
    tape: &'t JsonTape<'a>,
    cur: usize,
    end: usize,
}

impl<'t, 'a> Iterator for TapeObjectIter<'t, 'a> {
    type Item = (RawJsonStr<'a>, TapeValue<'t, 'a>);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.cur >= self.end {
            return None;
        }
        let TapeNode::Str {
            start,
            len,
            escaped,
        } = self.tape.node(self.cur)
        else {
            self.cur = self.end;
            return None;
        };
        let key = RawJsonStr {
            raw: self.tape.slice(start, len),
            escaped,
        };
        let val_idx = self.cur + 1;
        let val = TapeValue {
            tape: self.tape,
            idx: val_idx,
        };
        self.cur = self.tape.next_sibling(val_idx);
        Some((key, val))
    }
}

/// Validates and normalizes `input` into compact canonical JSON text (sorted unique object keys,
/// last-wins on duplicates, canonical string escaping, verbatim RFC 8259 numbers).
///
/// Uses a zero-allocation single-pass fast path when `input` is already canonical, falling back
/// to the flat [`JsonTape`] only when whitespace removal, key sorting/deduplication, or escape
/// canonicalization is required.
///
/// # Errors
///
/// Returns [`crate::Error::InvalidJson`] if `input` is not valid RFC 8259 JSON.
pub fn normalize_json(input: &str) -> Result<String> {
    normalize_json_tracked(input, SharedResources::default())
}

/// [`normalize_json`] with [`JsonTape`] heap allocations charged against `res` (`ADR-0113`).
///
/// # Errors
///
/// Returns [`crate::Error::InvalidJson`] if `input` is not valid RFC 8259 JSON, or
/// [`crate::Error::MemoryBudgetExceeded`] if tape allocation exceeds `res`.
pub fn normalize_json_tracked(input: &str, res: SharedResources) -> Result<String> {
    if is_already_canonical_json(input)? {
        return Ok(input.to_owned());
    }
    let tape = JsonTape::parse_tracked(input, res)?;
    Ok(tape.to_canonical_string())
}

/// Exact arbitrary-precision decimal equality for RFC 8259 JSON number lexemes (`1 == 1.0 == 1e0`,
/// `-0 == 0`, exact >2^53 integers) without heap allocation or lossy `f64` conversion.
pub(crate) fn json_numbers_equal(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    struct DecView<'a> {
        neg: bool,
        int_part: &'a [u8],
        frac_part: &'a [u8],
        first_nz: usize,
        last_nz: usize,
        norm_exp: i128,
        zero: bool,
    }
    impl<'a> DecView<'a> {
        fn parse(s: &'a str) -> Option<Self> {
            let (neg, rest) = match s.strip_prefix('-') {
                Some(r) => (true, r),
                None => (false, s),
            };
            let (mantissa, exp) = match rest.find(['e', 'E']) {
                Some(idx) => {
                    let e_str = &rest[idx + 1..];
                    let e = e_str.parse::<i128>().ok()?;
                    (&rest[..idx], e)
                }
                None => (rest, 0i128),
            };
            let mb = mantissa.as_bytes();
            let (int_part, frac_part) = match mantissa.find('.') {
                Some(dot) => (&mb[..dot], &mb[dot + 1..]),
                None => (mb, &[][..]),
            };
            let mut first_nz: Option<usize> = None;
            let mut last_nz: usize = 0;
            for (pos, &ch) in int_part.iter().chain(frac_part.iter()).enumerate() {
                if ch != b'0' {
                    if first_nz.is_none() {
                        first_nz = Some(pos);
                    }
                    last_nz = pos;
                }
            }
            let Some(first) = first_nz else {
                return Some(Self {
                    neg: false,
                    int_part: &[],
                    frac_part: &[],
                    first_nz: 0,
                    last_nz: 0,
                    norm_exp: 0,
                    zero: true,
                });
            };
            let norm_exp = exp
                .checked_add(int_part.len() as i128)?
                .checked_sub(first as i128)?
                .checked_sub(1)?;
            Some(Self {
                neg,
                int_part,
                frac_part,
                first_nz: first,
                last_nz,
                norm_exp,
                zero: false,
            })
        }

        fn digits(&self) -> impl Iterator<Item = u8> + 'a {
            let int_len = self.int_part.len();
            let int_start = self.first_nz.min(int_len);
            let int_end = (self.last_nz + 1).min(int_len);
            let frac_start = self.first_nz.saturating_sub(int_len);
            let frac_end = (self.last_nz + 1).saturating_sub(int_len);
            self.int_part[int_start..int_end]
                .iter()
                .chain(self.frac_part[frac_start..frac_end].iter())
                .copied()
        }
    }

    let (Some(va), Some(vb)) = (DecView::parse(a), DecView::parse(b)) else {
        return false;
    };
    if va.zero && vb.zero {
        return true;
    }
    if va.zero != vb.zero || va.neg != vb.neg || va.norm_exp != vb.norm_exp {
        return false;
    }
    va.digits().eq(vb.digits())
}
