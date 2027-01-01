//! Non-recursive, linear-time Thompson NFA POSIX regex engine (zero external dependencies).
//!
//! Guarantees:
//! - **No stack overflow:** both parsing and NFA compilation use explicit heap stacks with hard
//!   nesting (`MAX_REGEX_NESTING`) and instruction (`MAX_REGEX_STATES`) caps.
//! - **No catastrophic backtracking:** sparse-set Thompson NFA simulation visits each NFA state at
//!   most once per input character ($O(n \cdot m)$ worst-case time, zero allocations per step).
//! - **Cooperative cancellation:** checks `rc.check_cancel()` during compilation and
//!   every 256 input characters so huge inputs promptly honour `statement_timeout` and
//!   `CancelRequest`.
//! - **Fast ordinary queries:** thread-local compiled-pattern cache (64 entries), ASCII fast path,
//!   and literal-prefix prefilter for unanchored patterns.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::Arc;

use rizzdb_core::ctx::Resources;
use rizzdb_core::{Error, Result};

const MAX_REGEX_PATTERN_BYTES: usize = 64 * 1024;
const MAX_REGEX_NESTING: usize = 64;
const MAX_REGEX_NODES: usize = 4096;
const MAX_REGEX_STATES: usize = 4096;
const MAX_REPEAT_BOUND: usize = 1024;
const MAX_CLASS_RANGES: usize = 256;
const COMPILE_CACHE_CAP: usize = 64;

fn regex_err(message: impl Into<String>) -> Error {
    Error::InvalidRegularExpression {
        message: message.into(),
    }
}

/// Evaluates PostgreSQL `~` / `~*` regex matching using the cached Thompson NFA engine.
pub(crate) fn pg_regex_match(
    rc: &dyn Resources,
    text: &str,
    pattern: &str,
    case_insensitive: bool,
) -> Result<bool> {
    rc.check_cancel()?;
    let compiled = get_or_compile(rc, pattern, case_insensitive)?;
    compiled.is_match(rc, text)
}

pub(super) const MAX_CAPTURE_GROUPS: usize = 64;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct RegexOpts {
    pub(super) case_insensitive: bool,
    pub(super) dot_no_newline: bool,
    pub(super) line_anchors: bool,
    pub(super) expanded: bool,
}

#[derive(Clone, Debug)]
pub(super) struct CharClass {
    pub(super) negated: bool,
    pub(super) ranges: Vec<(char, char)>,
}

impl CharClass {
    /// Builds a canonical `CharClass` with sorted, merged non-overlapping/non-adjacent ranges
    /// so [`Self::contains_char`] can use binary search safely across all constructors.
    pub(super) fn new(negated: bool, mut ranges: Vec<(char, char)>) -> Self {
        ranges.sort_unstable_by_key(|&(lo, hi)| (lo, hi));
        let mut merged: Vec<(char, char)> = Vec::with_capacity(ranges.len());
        for (lo, hi) in ranges {
            if let Some(last) = merged.last_mut()
                && (lo as u32) <= (last.1 as u32).saturating_add(1)
            {
                if hi > last.1 {
                    last.1 = hi;
                }
            } else {
                merged.push((lo, hi));
            }
        }
        Self {
            negated,
            ranges: merged,
        }
    }

    #[inline]
    fn contains_char(&self, ch: char) -> bool {
        self.ranges
            .binary_search_by(|&(lo, hi)| {
                if ch < lo {
                    std::cmp::Ordering::Greater
                } else if ch > hi {
                    std::cmp::Ordering::Less
                } else {
                    std::cmp::Ordering::Equal
                }
            })
            .is_ok()
    }

    pub(super) fn matches(&self, ch: char) -> bool {
        self.contains_char(ch) != self.negated
    }

    pub(super) fn matches_case_insensitive(&self, ch: char) -> bool {
        let hit = if ch.is_ascii() {
            let lc = ch.to_ascii_lowercase();
            let uc = ch.to_ascii_uppercase();
            self.contains_char(lc) || self.contains_char(uc)
        } else {
            let mut matched = false;
            for lc in ch.to_lowercase() {
                if self.contains_char(lc) {
                    matched = true;
                    break;
                }
            }
            if !matched {
                for uc in ch.to_uppercase() {
                    if self.contains_char(uc) {
                        matched = true;
                        break;
                    }
                }
            }
            matched
        };
        hit != self.negated
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Inst {
    Char(char),
    Any,
    Class(u32),
    StartAnchor,
    EndAnchor,
    Save(u16),
    Split(u32, u32),
    Jump(u32),
    Match,
}

#[derive(Debug)]
pub(super) struct CompiledRegex {
    pub(super) insts: Vec<Inst>,
    pub(super) classes: Vec<CharClass>,
    pub(super) case_insensitive: bool,
    pub(super) dot_no_newline: bool,
    pub(super) line_anchors: bool,
    pub(super) num_captures: u16,
    anchored_start: bool,
    /// Optional required ASCII literal prefix at the start of any match (case-sensitive only).
    literal_prefix: Option<String>,
}

impl CompiledRegex {
    fn is_match(&self, rc: &dyn Resources, text: &str) -> Result<bool> {
        // Fast path: if a case-sensitive pattern requires a non-empty literal prefix, check it
        // immediately before running the NFA.
        if let Some(ref prefix) = self.literal_prefix {
            if self.anchored_start {
                if !text.starts_with(prefix.as_str()) {
                    return Ok(false);
                }
            } else if !text.contains(prefix.as_str()) {
                return Ok(false);
            }
        }

        SIM_SCRATCH.with(|cell| {
            let mut scratch = cell.borrow_mut();
            self.run_nfa(rc, text, &mut scratch)
        })
    }

    fn run_nfa(&self, rc: &dyn Resources, text: &str, scratch: &mut SimScratch) -> Result<bool> {
        let n_states = self.insts.len();
        scratch.reset(n_states);

        // If the pattern is case-insensitive and text is pure ASCII, avoid allocating a lowercased
        // String; for non-ASCII case-insensitive text, reserve worst-case UTF-8 lowercase
        // expansion (3x bytes) against the active query memory pool before allocating.
        if self.case_insensitive && !text.is_ascii() {
            rc.check_cancel()?;
            let mut guard = rizzdb_core::ctx::Reservation::new(rc);
            if rc.metered() {
                guard.grow(text.len().saturating_mul(3))?;
            }
            let lowered = text.to_lowercase();
            return self.run_nfa_chars(rc, &lowered, true, scratch);
        }
        self.run_nfa_chars(rc, text, false, scratch)
    }

    fn run_nfa_chars(
        &self,
        rc: &dyn Resources,
        text: &str,
        already_lowered: bool,
        scratch: &mut SimScratch,
    ) -> Result<bool> {
        let ci_ascii = self.case_insensitive && !already_lowered;
        let is_empty = text.is_empty();

        // Seed initial state set at position 0 (before first char).
        scratch.next_gen();
        if self.add_epsilon(0, true, is_empty, scratch) {
            return Ok(true);
        }
        scratch.seeding = false;

        let mut chars = text.chars().peekable();
        let mut char_idx = 0usize;
        while let Some(raw_ch) = chars.next() {
            if char_idx & 0xff == 0 {
                rc.check_cancel()?;
            }
            char_idx += 1;
            let at_end = chars.peek().is_none();
            let ch = if ci_ascii {
                raw_ch.to_ascii_lowercase()
            } else {
                raw_ch
            };

            scratch.next.clear();
            scratch.next_gen();

            // Step every active state on `ch`.
            let curr_len = scratch.curr.len();
            for i in 0..curr_len {
                let pc = scratch.curr[i];
                let matched = match self.insts[pc as usize] {
                    Inst::Char(expected) => ch == expected,
                    Inst::Any => true,
                    Inst::Class(cid) => {
                        let cls = &self.classes[cid as usize];
                        if self.case_insensitive {
                            cls.matches_case_insensitive(raw_ch)
                        } else {
                            cls.matches(ch)
                        }
                    }
                    Inst::StartAnchor
                    | Inst::EndAnchor
                    | Inst::Save(_)
                    | Inst::Split(_, _)
                    | Inst::Jump(_)
                    | Inst::Match => false,
                };
                if matched && self.add_epsilon(pc + 1, false, at_end, scratch) {
                    return Ok(true);
                }
            }

            // For unanchored patterns, a new match may start at the position right after `ch`.
            if !self.anchored_start && self.add_epsilon(0, false, at_end, scratch) {
                return Ok(true);
            }

            std::mem::swap(&mut scratch.curr, &mut scratch.next);
            if scratch.curr.is_empty() && self.anchored_start {
                return Ok(false);
            }
        }

        Ok(false)
    }

    /// Computes the epsilon-closure from `start_pc` into `scratch.curr` (while seeding pos 0) or
    /// `scratch.next` (during stepping), deduplicating via `scratch.seen[pc] == scratch.gen`.
    fn add_epsilon(
        &self,
        start_pc: u32,
        at_start: bool,
        at_end: bool,
        scratch: &mut SimScratch,
    ) -> bool {
        scratch.eps_stack.clear();
        scratch.eps_stack.push(start_pc);
        let epoch = scratch.epoch;
        while let Some(pc) = scratch.eps_stack.pop() {
            let idx = pc as usize;
            if scratch.seen[idx] == epoch {
                continue;
            }
            scratch.seen[idx] = epoch;
            match self.insts[idx] {
                Inst::Match => return true,
                Inst::Jump(target) => scratch.eps_stack.push(target),
                Inst::Save(_) => scratch.eps_stack.push(pc + 1),
                Inst::Split(a, b) => {
                    scratch.eps_stack.push(b);
                    scratch.eps_stack.push(a);
                }
                Inst::StartAnchor => {
                    if at_start {
                        scratch.eps_stack.push(pc + 1);
                    }
                }
                Inst::EndAnchor => {
                    if at_end {
                        scratch.eps_stack.push(pc + 1);
                    }
                }
                Inst::Char(_) | Inst::Any | Inst::Class(_) => {
                    if scratch.seeding {
                        scratch.curr.push(pc);
                    } else {
                        scratch.next.push(pc);
                    }
                }
            }
        }
        false
    }
}

struct SimScratch {
    curr: Vec<u32>,
    next: Vec<u32>,
    seen: Vec<u32>,
    eps_stack: Vec<u32>,
    epoch: u32,
    seeding: bool,
}

impl SimScratch {
    fn new() -> Self {
        Self {
            curr: Vec::new(),
            next: Vec::new(),
            seen: Vec::new(),
            eps_stack: Vec::new(),
            epoch: 0,
            seeding: false,
        }
    }

    fn reset(&mut self, n_states: usize) {
        self.curr.clear();
        self.next.clear();
        self.eps_stack.clear();
        if self.seen.len() < n_states {
            // alloc-bounded: compiled NFA state count <= MAX_STATES
            self.seen.resize(n_states, 0);
        }
        self.seeding = true;
    }

    fn next_gen(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        if self.epoch == 0 {
            self.seen.fill(0);
            self.epoch = 1;
        }
    }
}

struct CompileCache {
    entries: VecDeque<((String, bool), Arc<CompiledRegex>)>,
}

impl CompileCache {
    fn new() -> Self {
        Self {
            entries: VecDeque::with_capacity(COMPILE_CACHE_CAP),
        }
    }

    fn get(&mut self, pattern: &str, ci: bool) -> Option<Arc<CompiledRegex>> {
        let pos = self
            .entries
            .iter()
            .position(|((p, c), _)| *c == ci && p == pattern)?;
        let entry = self.entries.remove(pos)?;
        let res = Arc::clone(&entry.1);
        self.entries.push_front(entry);
        Some(res)
    }

    fn insert(&mut self, pattern: String, ci: bool, compiled: Arc<CompiledRegex>) {
        if self.entries.len() >= COMPILE_CACHE_CAP {
            self.entries.pop_back();
        }
        self.entries.push_front(((pattern, ci), compiled));
    }
}

// thread-local: a matching scratch buffer and a compiled-pattern cache keyed by the pattern.
thread_local! {
    static SIM_SCRATCH: RefCell<SimScratch> = RefCell::new(SimScratch::new());
    static COMPILE_CACHE: RefCell<CompileCache> = RefCell::new(CompileCache::new());
}

fn get_or_compile(
    rc: &dyn Resources,
    pattern: &str,
    case_insensitive: bool,
) -> Result<Arc<CompiledRegex>> {
    if let Some(hit) = COMPILE_CACHE.with(|c| c.borrow_mut().get(pattern, case_insensitive)) {
        return Ok(hit);
    }
    let compiled = Arc::new(compile_regex(rc, pattern, case_insensitive)?);
    if pattern.len() <= 1024 {
        COMPILE_CACHE.with(|c| {
            c.borrow_mut()
                .insert(pattern.to_owned(), case_insensitive, Arc::clone(&compiled));
        });
    }
    Ok(compiled)
}

// ---------------------------------------------------------------------------
// Iterative Arena AST Parser + Iterative Thompson NFA Compiler
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
enum AstNode {
    Empty,
    StartAnchor,
    EndAnchor,
    Any,
    Literal(char),
    Class(u32),
    Seq(Vec<u32>),
    Alt(Vec<u32>),
    Capture {
        group: u16,
        inner: u32,
    },
    Repeat {
        inner: u32,
        min: usize,
        max: Option<usize>,
        lazy: bool,
    },
}

struct GroupFrame {
    branches: Vec<u32>,
    seq: Vec<u32>,
    /// Whether the most recently pushed item in `seq` can take a quantifier.
    last_quantifiable: bool,
    /// Optional 1-based capture group index (`None` for root or `(?:...)`).
    capture_group: Option<u16>,
}

impl GroupFrame {
    fn new(capture_group: Option<u16>) -> Self {
        Self {
            branches: Vec::new(),
            seq: Vec::new(),
            last_quantifiable: false,
            capture_group,
        }
    }
}

struct Parser<'a> {
    pat: &'a [char],
    pos: usize,
    case_insensitive: bool,
    expanded: bool,
    capture: bool,
    next_capture: u16,
    nodes: Vec<AstNode>,
    classes: Vec<CharClass>,
}

impl<'a> Parser<'a> {
    fn push_node(&mut self, node: AstNode) -> Result<u32> {
        if self.nodes.len() >= MAX_REGEX_NODES {
            return Err(regex_err(format!(
                "regular expression exceeds maximum complexity ({MAX_REGEX_NODES} nodes)"
            )));
        }
        let id = self.nodes.len() as u32;
        self.nodes.push(node);
        Ok(id)
    }

    fn push_class(&mut self, cls: CharClass) -> Result<u32> {
        let id = self.classes.len() as u32;
        self.classes.push(cls);
        self.push_node(AstNode::Class(id))
    }

    fn is_empty(&self, id: u32) -> bool {
        matches!(self.nodes[id as usize], AstNode::Empty)
    }

    /// Returns `true` when `id` can only ever match the empty string without consuming characters
    /// (e.g. `()`, `(())`, `()()`), so repeating it more than once adds no matchable states.
    fn is_zero_width_only(&self, id: u32) -> bool {
        let mut stack = vec![id];
        while let Some(cur) = stack.pop() {
            match &self.nodes[cur as usize] {
                AstNode::Empty => {}
                AstNode::Capture { inner, .. } => stack.push(*inner),
                AstNode::Seq(items) | AstNode::Alt(items) => stack.extend(items.iter().copied()),
                AstNode::Repeat { inner, .. } => stack.push(*inner),
                _ => return false,
            }
        }
        true
    }

    fn push_repeat(
        &mut self,
        inner: u32,
        min: usize,
        max: Option<usize>,
        lazy: bool,
    ) -> Result<u32> {
        if self.is_empty(inner) || (min == 0 && max == Some(0)) {
            return self.push_node(AstNode::Empty);
        }
        if self.is_zero_width_only(inner) {
            if min >= 1 {
                return Ok(inner);
            }
            return self.push_node(AstNode::Repeat {
                inner,
                min: 0,
                max: Some(1),
                lazy,
            });
        }
        self.push_node(AstNode::Repeat {
            inner,
            min,
            max,
            lazy,
        })
    }

    fn fold_seq(&mut self, mut seq: Vec<u32>) -> Result<u32> {
        seq.retain(|&id| !self.is_empty(id));
        match seq.len() {
            0 => self.push_node(AstNode::Empty),
            1 => Ok(seq.pop().expect("len 1")),
            _ => self.push_node(AstNode::Seq(seq)),
        }
    }

    fn fold_frame(&mut self, mut frame: GroupFrame) -> Result<u32> {
        let last = self.fold_seq(frame.seq)?;
        frame.branches.push(last);
        let body = if frame.branches.len() == 1 {
            frame.branches.pop().expect("len 1")
        } else if frame.branches.iter().all(|&id| self.is_empty(id)) {
            self.push_node(AstNode::Empty)?
        } else {
            self.push_node(AstNode::Alt(frame.branches))?
        };
        if let Some(group) = frame.capture_group {
            self.push_node(AstNode::Capture { group, inner: body })
        } else {
            Ok(body)
        }
    }

    fn parse(&mut self, rc: &dyn Resources) -> Result<u32> {
        let mut stack = vec![GroupFrame::new(None)];
        while self.pos < self.pat.len() {
            if self.pos & 0xff == 0 {
                rc.check_cancel()?;
            }
            let c = self.pat[self.pos];
            if self.expanded {
                if c.is_whitespace() {
                    self.pos += 1;
                    continue;
                }
                if c == '#' {
                    self.pos += 1;
                    while self.pos < self.pat.len() && self.pat[self.pos] != '\n' {
                        self.pos += 1;
                    }
                    continue;
                }
            }
            match c {
                '|' => {
                    self.pos += 1;
                    let frame = stack.last_mut().expect("non-empty frame stack");
                    let seq = std::mem::take(&mut frame.seq);
                    frame.last_quantifiable = false;
                    let branch = self.fold_seq(seq)?;
                    stack
                        .last_mut()
                        .expect("non-empty frame stack")
                        .branches
                        .push(branch);
                }
                '(' => {
                    self.pos += 1;
                    if stack.len() > MAX_REGEX_NESTING {
                        return Err(regex_err(format!(
                            "regular expression nesting exceeds maximum depth ({MAX_REGEX_NESTING})"
                        )));
                    }
                    // Accept non-capturing group prefix `(?:...)`.
                    let capture_group = if self.pos + 1 < self.pat.len()
                        && self.pat[self.pos] == '?'
                        && self.pat[self.pos + 1] == ':'
                    {
                        self.pos += 2;
                        None
                    } else if !self.capture {
                        None
                    } else {
                        if usize::from(self.next_capture) >= MAX_CAPTURE_GROUPS {
                            return Err(regex_err(format!(
                                "regular expression exceeds maximum capture groups ({MAX_CAPTURE_GROUPS})"
                            )));
                        }
                        self.next_capture += 1;
                        Some(self.next_capture)
                    };
                    stack.push(GroupFrame::new(capture_group));
                }
                ')' => {
                    self.pos += 1;
                    if stack.len() <= 1 {
                        return Err(regex_err("parentheses () not balanced"));
                    }
                    let frame = stack.pop().expect("checked len > 1");
                    let node = self.fold_frame(frame)?;
                    let parent = stack.last_mut().expect("non-empty frame stack");
                    parent.seq.push(node);
                    parent.last_quantifiable = true;
                }
                '*' | '+' | '?' => {
                    let frame = stack.last_mut().expect("non-empty frame stack");
                    if !frame.last_quantifiable {
                        return Err(regex_err("quantifier operand invalid"));
                    }
                    let inner = frame.seq.pop().expect("quantifiable implies non-empty seq");
                    frame.last_quantifiable = false;
                    self.pos += 1;
                    // Consume optional non-greedy modifier (`*?`, `+?`, `??`).
                    let lazy = if self.pos < self.pat.len() && self.pat[self.pos] == '?' {
                        self.pos += 1;
                        true
                    } else {
                        false
                    };
                    let (min, max) = match c {
                        '*' => (0, None),
                        '+' => (1, None),
                        '?' => (0, Some(1)),
                        _ => unreachable!(),
                    };
                    let rep = self.push_repeat(inner, min, max, lazy)?;
                    stack
                        .last_mut()
                        .expect("non-empty frame stack")
                        .seq
                        .push(rep);
                }
                '{' => {
                    if let Some((min, max, next_pos)) = self.try_parse_brace_quantifier()? {
                        let frame = stack.last_mut().expect("non-empty frame stack");
                        if !frame.last_quantifiable {
                            return Err(regex_err("quantifier operand invalid"));
                        }
                        let inner = frame.seq.pop().expect("quantifiable implies non-empty seq");
                        frame.last_quantifiable = false;
                        self.pos = next_pos;
                        let lazy = if self.pos < self.pat.len() && self.pat[self.pos] == '?' {
                            self.pos += 1;
                            true
                        } else {
                            false
                        };
                        let rep = self.push_repeat(inner, min, max, lazy)?;
                        stack
                            .last_mut()
                            .expect("non-empty frame stack")
                            .seq
                            .push(rep);
                    } else {
                        self.pos += 1;
                        let lit = self.push_node(AstNode::Literal('{'))?;
                        let frame = stack.last_mut().expect("non-empty frame stack");
                        frame.seq.push(lit);
                        frame.last_quantifiable = true;
                    }
                }
                '^' => {
                    self.pos += 1;
                    let node = self.push_node(AstNode::StartAnchor)?;
                    let frame = stack.last_mut().expect("non-empty frame stack");
                    frame.seq.push(node);
                    frame.last_quantifiable = false;
                }
                '$' => {
                    self.pos += 1;
                    let node = self.push_node(AstNode::EndAnchor)?;
                    let frame = stack.last_mut().expect("non-empty frame stack");
                    frame.seq.push(node);
                    frame.last_quantifiable = false;
                }
                '.' => {
                    self.pos += 1;
                    let node = self.push_node(AstNode::Any)?;
                    let frame = stack.last_mut().expect("non-empty frame stack");
                    frame.seq.push(node);
                    frame.last_quantifiable = true;
                }
                '[' => {
                    let cls = self.parse_class()?;
                    let node = self.push_class(cls)?;
                    let frame = stack.last_mut().expect("non-empty frame stack");
                    frame.seq.push(node);
                    frame.last_quantifiable = true;
                }
                '\\' => {
                    self.pos += 1;
                    if self.pos >= self.pat.len() {
                        return Err(regex_err("invalid escape \\ sequence"));
                    }
                    let esc = self.pat[self.pos];
                    self.pos += 1;
                    let node = self.parse_escape(esc)?;
                    let frame = stack.last_mut().expect("non-empty frame stack");
                    frame.seq.push(node);
                    frame.last_quantifiable = true;
                }
                other => {
                    self.pos += 1;
                    let node = self.push_literal(other)?;
                    let frame = stack.last_mut().expect("non-empty frame stack");
                    frame.seq.push(node);
                    frame.last_quantifiable = true;
                }
            }
        }
        if stack.len() != 1 {
            return Err(regex_err("parentheses () not balanced"));
        }
        let root = stack.pop().expect("len == 1");
        self.fold_frame(root)
    }

    fn push_literal(&mut self, ch: char) -> Result<u32> {
        if !self.case_insensitive {
            return self.push_node(AstNode::Literal(ch));
        }
        if ch.is_ascii() {
            return self.push_node(AstNode::Literal(ch.to_ascii_lowercase()));
        }
        let mut seq = Vec::new();
        for lc in ch.to_lowercase() {
            seq.push(self.push_node(AstNode::Literal(lc))?);
        }
        self.fold_seq(seq)
    }

    fn parse_escape(&mut self, esc: char) -> Result<u32> {
        match esc {
            'd' => self.push_class(CharClass::new(false, vec![('0', '9')])),
            'D' => self.push_class(CharClass::new(true, vec![('0', '9')])),
            'w' => self.push_class(CharClass::new(
                false,
                vec![('a', 'z'), ('A', 'Z'), ('0', '9'), ('_', '_')],
            )),
            'W' => self.push_class(CharClass::new(
                true,
                vec![('a', 'z'), ('A', 'Z'), ('0', '9'), ('_', '_')],
            )),
            's' => self.push_class(CharClass::new(
                false,
                vec![
                    (' ', ' '),
                    ('\t', '\t'),
                    ('\n', '\n'),
                    ('\r', '\r'),
                    ('\x0c', '\x0c'),
                    ('\x0b', '\x0b'),
                ],
            )),
            'S' => self.push_class(CharClass::new(
                true,
                vec![
                    (' ', ' '),
                    ('\t', '\t'),
                    ('\n', '\n'),
                    ('\r', '\r'),
                    ('\x0c', '\x0c'),
                    ('\x0b', '\x0b'),
                ],
            )),
            't' => self.push_node(AstNode::Literal('\t')),
            'n' => self.push_node(AstNode::Literal('\n')),
            'r' => self.push_node(AstNode::Literal('\r')),
            '1'..='9' => Err(regex_err("backreferences are not supported")),
            other => self.push_literal(other),
        }
    }

    /// Parses `{m}`, `{m,}`, or `{m,n}` starting at `self.pos` (pointing at `'{'`).
    /// Returns `Ok(None)` if `'{'` does not start a digit-based repetition bound.
    fn try_parse_brace_quantifier(&self) -> Result<Option<(usize, Option<usize>, usize)>> {
        let mut p = self.pos + 1;
        if p >= self.pat.len() || !self.pat[p].is_ascii_digit() {
            return Ok(None);
        }
        let mut min: usize = 0;
        while p < self.pat.len() && self.pat[p].is_ascii_digit() {
            let d = (self.pat[p] as u8 - b'0') as usize;
            min = min.saturating_mul(10).saturating_add(d);
            p += 1;
        }
        if p >= self.pat.len() {
            return Err(regex_err("braces {} not balanced"));
        }
        if self.pat[p] == '}' {
            if min > MAX_REPEAT_BOUND {
                return Err(regex_err(format!(
                    "repetition bound exceeds maximum ({MAX_REPEAT_BOUND})"
                )));
            }
            return Ok(Some((min, Some(min), p + 1)));
        }
        if self.pat[p] != ',' {
            return Ok(None);
        }
        p += 1;
        if p >= self.pat.len() {
            return Err(regex_err("braces {} not balanced"));
        }
        if self.pat[p] == '}' {
            if min > MAX_REPEAT_BOUND {
                return Err(regex_err(format!(
                    "repetition bound exceeds maximum ({MAX_REPEAT_BOUND})"
                )));
            }
            return Ok(Some((min, None, p + 1)));
        }
        if !self.pat[p].is_ascii_digit() {
            return Err(regex_err("invalid repetition count(s)"));
        }
        let mut max: usize = 0;
        while p < self.pat.len() && self.pat[p].is_ascii_digit() {
            let d = (self.pat[p] as u8 - b'0') as usize;
            max = max.saturating_mul(10).saturating_add(d);
            p += 1;
        }
        if p >= self.pat.len() || self.pat[p] != '}' {
            return Err(regex_err("braces {} not balanced"));
        }
        if max < min {
            return Err(regex_err("invalid repetition count(s)"));
        }
        if max > MAX_REPEAT_BOUND {
            return Err(regex_err(format!(
                "repetition bound exceeds maximum ({MAX_REPEAT_BOUND})"
            )));
        }
        Ok(Some((min, Some(max), p + 1)))
    }

    fn push_class_ranges(ranges: &mut Vec<(char, char)>, items: &[(char, char)]) -> Result<()> {
        if ranges.len().saturating_add(items.len()) > MAX_CLASS_RANGES {
            return Err(regex_err(format!(
                "character class exceeds maximum range limit ({MAX_CLASS_RANGES})"
            )));
        }
        ranges.extend_from_slice(items);
        Ok(())
    }

    fn parse_class(&mut self) -> Result<CharClass> {
        self.pos += 1; // skip '['
        let negated = if self.pos < self.pat.len() && self.pat[self.pos] == '^' {
            self.pos += 1;
            true
        } else {
            false
        };
        let mut ranges = Vec::new();
        let mut first = true;
        while self.pos < self.pat.len() && (first || self.pat[self.pos] != ']') {
            first = false;
            if self.pat[self.pos] == '\\' {
                self.pos += 1;
                if self.pos >= self.pat.len() {
                    return Err(regex_err("invalid escape \\ sequence"));
                }
                let esc = self.pat[self.pos];
                self.pos += 1;
                match esc {
                    'd' => {
                        Self::push_class_ranges(&mut ranges, &[('0', '9')])?;
                        continue;
                    }
                    'w' => {
                        Self::push_class_ranges(
                            &mut ranges,
                            &[('a', 'z'), ('A', 'Z'), ('0', '9'), ('_', '_')],
                        )?;
                        continue;
                    }
                    's' => {
                        Self::push_class_ranges(
                            &mut ranges,
                            &[
                                (' ', ' '),
                                ('\t', '\t'),
                                ('\n', '\n'),
                                ('\r', '\r'),
                                ('\x0b', '\x0b'),
                                ('\x0c', '\x0c'),
                            ],
                        )?;
                        continue;
                    }
                    't' => {
                        self.push_class_atom('\t', &mut ranges)?;
                        continue;
                    }
                    'n' => {
                        self.push_class_atom('\n', &mut ranges)?;
                        continue;
                    }
                    'r' => {
                        self.push_class_atom('\r', &mut ranges)?;
                        continue;
                    }
                    other => {
                        self.push_class_atom(other, &mut ranges)?;
                        continue;
                    }
                }
            }
            let start = self.pat[self.pos];
            self.pos += 1;
            self.push_class_atom(start, &mut ranges)?;
        }
        if self.pos >= self.pat.len() || self.pat[self.pos] != ']' {
            return Err(regex_err("brackets [] not balanced"));
        }
        self.pos += 1;
        Ok(CharClass::new(negated, ranges))
    }

    fn push_class_atom(&mut self, start: char, ranges: &mut Vec<(char, char)>) -> Result<()> {
        if self.pos + 1 < self.pat.len()
            && self.pat[self.pos] == '-'
            && self.pat[self.pos + 1] != ']'
        {
            self.pos += 1; // skip '-'
            let end = if self.pat[self.pos] == '\\' {
                self.pos += 1;
                if self.pos >= self.pat.len() {
                    return Err(regex_err("invalid escape \\ sequence"));
                }
                let c = self.pat[self.pos];
                self.pos += 1;
                match c {
                    't' => '\t',
                    'n' => '\n',
                    'r' => '\r',
                    other => other,
                }
            } else {
                let c = self.pat[self.pos];
                self.pos += 1;
                c
            };
            if start > end {
                return Err(regex_err("invalid character range"));
            }
            Self::push_class_ranges(ranges, &[(start, end)])?;
        } else {
            Self::push_class_ranges(ranges, &[(start, start)])?;
        }
        Ok(())
    }
}

/// Explicit-stack compiler from Arena AST (`nodes`) to Thompson NFA bytecode (`Vec<Inst>`).
enum CompileTask {
    Emit(u32),
    /// Emit `Inst::Save(slot)`.
    EmitSave(u16),
    /// Patch `insts[slot]` from `Split(a, 0)` to `Split(a, current_pc)`.
    PatchSplitSecond(u32),
    /// Patch `insts[slot]` from `Split(0, b)` to `Split(current_pc, b)` (lazy quantifier).
    PatchSplitFirst(u32),
    /// Emit `Jump(loop_split_pc)` at end of `*` body.
    EmitJump(u32),
    /// Emit `Split(body_pc, current_pc + 1)` (greedy) or `Split(current_pc + 1, body_pc)` (lazy)
    /// at end of `+` body.
    EmitSplitBack {
        target: u32,
        lazy: bool,
    },
    /// Emit `Jump(end_placeholder)` and push its slot onto `alt_ends` top vec.
    RecordAltEnd,
    /// Finish an `Alt` by popping `alt_ends` and patching every branch end `Jump` to `current_pc`.
    FinishAlt,
    /// Emit `Split(next_pc, 0)` where `0` will be patched after the next branch; push patch slot.
    StartAltBranch {
        has_more: bool,
    },
    /// Patch the `Split(a, 0)` slot stored in `alt_splits` top to `current_pc`.
    PatchAltSplit,
}

fn compile_regex(
    rc: &dyn Resources,
    pattern: &str,
    case_insensitive: bool,
) -> Result<CompiledRegex> {
    compile_regex_inner(
        rc,
        pattern,
        RegexOpts {
            case_insensitive,
            ..RegexOpts::default()
        },
        false,
    )
}

pub(super) fn compile_regex_with_opts(
    rc: &dyn Resources,
    pattern: &str,
    opts: RegexOpts,
) -> Result<CompiledRegex> {
    compile_regex_inner(rc, pattern, opts, true)
}

fn compile_regex_inner(
    rc: &dyn Resources,
    pattern: &str,
    opts: RegexOpts,
    capture: bool,
) -> Result<CompiledRegex> {
    if pattern.len() > MAX_REGEX_PATTERN_BYTES {
        return Err(regex_err(format!(
            "regular expression exceeds maximum length ({MAX_REGEX_PATTERN_BYTES} bytes)"
        )));
    }
    let pat_chars: Vec<char> = pattern.chars().collect();
    let mut parser = Parser {
        pat: &pat_chars,
        pos: 0,
        case_insensitive: opts.case_insensitive,
        expanded: opts.expanded,
        capture,
        next_capture: 0,
        nodes: Vec::new(),
        classes: Vec::new(),
    };
    let root = parser.parse(rc)?;

    // Extract start-anchoring and optional literal prefix before compiling.
    let (anchored_start, literal_prefix) =
        extract_prefix(&parser.nodes, root, opts.case_insensitive);

    let mut insts: Vec<Inst> = Vec::new();
    let mut tasks: Vec<CompileTask> = if capture {
        vec![
            CompileTask::EmitSave(1),
            CompileTask::Emit(root),
            CompileTask::EmitSave(0),
        ]
    } else {
        vec![CompileTask::Emit(root)]
    };
    let mut alt_ends: Vec<Vec<u32>> = Vec::new();
    let mut alt_splits: Vec<u32> = Vec::new();

    let emit = |insts: &mut Vec<Inst>, inst: Inst| -> Result<u32> {
        if insts.len() >= MAX_REGEX_STATES {
            return Err(regex_err(format!(
                "regular expression exceeds maximum state limit ({MAX_REGEX_STATES})"
            )));
        }
        let pc = insts.len() as u32;
        insts.push(inst);
        Ok(pc)
    };

    const MAX_COMPILE_STEPS: usize = 65_536;
    let mut compile_steps = 0usize;

    while let Some(task) = tasks.pop() {
        compile_steps += 1;
        if compile_steps > MAX_COMPILE_STEPS {
            return Err(regex_err(format!(
                "regular expression exceeds maximum compile step limit ({MAX_COMPILE_STEPS})"
            )));
        }
        if (compile_steps & 255) == 0 {
            rc.check_cancel()?;
        }
        match task {
            CompileTask::EmitSave(slot) => {
                emit(&mut insts, Inst::Save(slot))?;
            }
            CompileTask::Emit(node_id) => match &parser.nodes[node_id as usize] {
                AstNode::Empty => {}
                AstNode::StartAnchor => {
                    emit(&mut insts, Inst::StartAnchor)?;
                }
                AstNode::EndAnchor => {
                    emit(&mut insts, Inst::EndAnchor)?;
                }
                AstNode::Any => {
                    emit(&mut insts, Inst::Any)?;
                }
                AstNode::Literal(c) => {
                    emit(&mut insts, Inst::Char(*c))?;
                }
                AstNode::Class(cid) => {
                    emit(&mut insts, Inst::Class(*cid))?;
                }
                AstNode::Capture { group, inner } => {
                    let g = *group;
                    let inner = *inner;
                    tasks.push(CompileTask::EmitSave(g * 2 + 1));
                    tasks.push(CompileTask::Emit(inner));
                    tasks.push(CompileTask::EmitSave(g * 2));
                }
                AstNode::Seq(items) => {
                    for &item in items.iter().rev() {
                        tasks.push(CompileTask::Emit(item));
                    }
                }
                AstNode::Alt(branches) => {
                    alt_ends.push(Vec::new());
                    tasks.push(CompileTask::FinishAlt);
                    let last_idx = branches.len() - 1;
                    for (idx, &br) in branches.iter().enumerate().rev() {
                        if idx < last_idx {
                            tasks.push(CompileTask::PatchAltSplit);
                            tasks.push(CompileTask::RecordAltEnd);
                        }
                        tasks.push(CompileTask::Emit(br));
                        if idx < last_idx {
                            tasks.push(CompileTask::StartAltBranch { has_more: true });
                        }
                    }
                }
                AstNode::Repeat {
                    inner,
                    min,
                    max,
                    lazy,
                } => {
                    let inner = *inner;
                    let min = *min;
                    let max = *max;
                    let lazy = *lazy;
                    if matches!(parser.nodes[inner as usize], AstNode::Empty) {
                        continue;
                    }
                    match (min, max) {
                        (0, Some(0)) => {}
                        (0, Some(1)) => {
                            let split_pc = emit(&mut insts, Inst::Split(0, 0))?;
                            let body_pc = insts.len() as u32;
                            if lazy {
                                insts[split_pc as usize] = Inst::Split(0, body_pc);
                                tasks.push(CompileTask::PatchSplitFirst(split_pc));
                            } else {
                                insts[split_pc as usize] = Inst::Split(body_pc, 0);
                                tasks.push(CompileTask::PatchSplitSecond(split_pc));
                            }
                            tasks.push(CompileTask::Emit(inner));
                        }
                        (0, None) => {
                            let split_pc = emit(&mut insts, Inst::Split(0, 0))?;
                            let body_pc = insts.len() as u32;
                            if lazy {
                                insts[split_pc as usize] = Inst::Split(0, body_pc);
                                tasks.push(CompileTask::PatchSplitFirst(split_pc));
                            } else {
                                insts[split_pc as usize] = Inst::Split(body_pc, 0);
                                tasks.push(CompileTask::PatchSplitSecond(split_pc));
                            }
                            tasks.push(CompileTask::EmitJump(split_pc));
                            tasks.push(CompileTask::Emit(inner));
                        }
                        (1, None) => {
                            let body_pc = insts.len() as u32;
                            tasks.push(CompileTask::EmitSplitBack {
                                target: body_pc,
                                lazy,
                            });
                            tasks.push(CompileTask::Emit(inner));
                        }
                        (m, None) => {
                            let plus_node = parser.push_node(AstNode::Repeat {
                                inner,
                                min: 1,
                                max: None,
                                lazy,
                            })?;
                            tasks.push(CompileTask::Emit(plus_node));
                            for _ in 0..(m - 1) {
                                tasks.push(CompileTask::Emit(inner));
                            }
                        }
                        (m, Some(n)) => {
                            let opt_count = n - m;
                            if opt_count > 0 {
                                let opt_node = parser.push_node(AstNode::Repeat {
                                    inner,
                                    min: 0,
                                    max: Some(1),
                                    lazy,
                                })?;
                                for _ in 0..opt_count {
                                    tasks.push(CompileTask::Emit(opt_node));
                                }
                            }
                            for _ in 0..m {
                                tasks.push(CompileTask::Emit(inner));
                            }
                        }
                    }
                }
            },
            CompileTask::PatchSplitSecond(slot) => {
                let target = insts.len() as u32;
                if let Inst::Split(a, _) = insts[slot as usize] {
                    insts[slot as usize] = Inst::Split(a, target);
                }
            }
            CompileTask::PatchSplitFirst(slot) => {
                let target = insts.len() as u32;
                if let Inst::Split(_, b) = insts[slot as usize] {
                    insts[slot as usize] = Inst::Split(target, b);
                }
            }
            CompileTask::EmitJump(target) => {
                emit(&mut insts, Inst::Jump(target))?;
            }
            CompileTask::EmitSplitBack { target, lazy } => {
                let next_pc = (insts.len() + 1) as u32;
                if lazy {
                    emit(&mut insts, Inst::Split(next_pc, target))?;
                } else {
                    emit(&mut insts, Inst::Split(target, next_pc))?;
                }
            }
            CompileTask::StartAltBranch { has_more } => {
                if has_more {
                    let split_pc = emit(&mut insts, Inst::Split(0, 0))?;
                    let body_pc = insts.len() as u32;
                    insts[split_pc as usize] = Inst::Split(body_pc, 0);
                    alt_splits.push(split_pc);
                }
            }
            CompileTask::RecordAltEnd => {
                let jmp_pc = emit(&mut insts, Inst::Jump(0))?;
                alt_ends.last_mut().expect("active alt").push(jmp_pc);
            }
            CompileTask::PatchAltSplit => {
                let split_pc = alt_splits.pop().expect("active alt split");
                let target = insts.len() as u32;
                if let Inst::Split(a, _) = insts[split_pc as usize] {
                    insts[split_pc as usize] = Inst::Split(a, target);
                }
            }
            CompileTask::FinishAlt => {
                let ends = alt_ends.pop().expect("active alt");
                let target = insts.len() as u32;
                for slot in ends {
                    insts[slot as usize] = Inst::Jump(target);
                }
            }
        }
    }

    emit(&mut insts, Inst::Match)?;
    Ok(CompiledRegex {
        insts,
        classes: parser.classes,
        case_insensitive: opts.case_insensitive,
        dot_no_newline: opts.dot_no_newline,
        line_anchors: opts.line_anchors,
        num_captures: parser.next_capture,
        anchored_start,
        literal_prefix,
    })
}

/// Inspects the top-level AST to detect leading `^` anchoring and a required literal prefix (for
/// case-sensitive patterns only).
fn extract_prefix(nodes: &[AstNode], root: u32, case_insensitive: bool) -> (bool, Option<String>) {
    let mut anchored = false;
    let mut prefix = String::new();
    let items: &[u32] = match &nodes[root as usize] {
        AstNode::Seq(v) => v.as_slice(),
        _ => std::slice::from_ref(&root),
    };
    for (idx, &id) in items.iter().enumerate() {
        match &nodes[id as usize] {
            AstNode::StartAnchor if idx == 0 => {
                anchored = true;
            }
            AstNode::Literal(c) if !case_insensitive => {
                prefix.push(*c);
            }
            _ => break,
        }
    }
    let lit = (!prefix.is_empty()).then_some(prefix);
    (anchored, lit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rizzdb_core::ctx::Unmetered;

    const RC: &Unmetered = &Unmetered { micros: 0 };
    use std::time::{Duration, Instant};

    #[test]
    fn deeply_nested_pattern_returns_2201b_without_stack_overflow() {
        let pat = "(".repeat(200_000);
        let err = pg_regex_match(RC, "a", &pat, false).unwrap_err();
        assert!(
            matches!(err, Error::InvalidRegularExpression { .. }),
            "expected InvalidRegularExpression, got {err:?}"
        );
        let balanced = format!("{}{}", "(".repeat(200), ")".repeat(200));
        let err = pg_regex_match(RC, "a", &balanced, false).unwrap_err();
        assert!(matches!(err, Error::InvalidRegularExpression { .. }));
    }

    #[test]
    #[allow(clippy::disallowed_methods)] // wall-clock bound check for linear-time NFA
    fn catastrophic_backtracking_patterns_finish_in_linear_time() {
        let text = "a".repeat(30_000);
        let start = Instant::now();
        assert!(!pg_regex_match(RC, &text, "(a*)*b", false).unwrap());
        assert!(!pg_regex_match(RC, &text, "(a+)+b", false).unwrap());
        assert!(!pg_regex_match(RC, &text, "((a*)*)*b", false).unwrap());
        assert!(!pg_regex_match(RC, "a".repeat(500).as_str(), "(a|aa)+b", false).unwrap());
        assert!(pg_regex_match(RC, &text, "(a*)*a", false).unwrap());
        assert!(pg_regex_match(RC, "aa", "(a|b)+", false).unwrap());
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_secs(2),
            "Thompson NFA took too long on backtracking patterns: {elapsed:?}"
        );
    }

    #[test]
    fn regex_respects_cooperative_cancellation() {
        struct Cancelled;
        impl Resources for Cancelled {
            fn check_cancel(&self) -> Result<()> {
                Err(Error::cancelled(rizzdb_core::CancelKind::UserRequest))
            }
            fn reserve(&self, _bytes: usize) -> Result<()> {
                Ok(())
            }
            fn release(&self, _bytes: usize) {}
            fn statement_micros(&self) -> i64 {
                0
            }
            fn time_zone(&self) -> &rizzdb_core::TimeZone {
                &rizzdb_core::TimeZone::UTC
            }
            fn is_read_only(&self) -> bool {
                false
            }
            fn enum_def(
                &self,
                _id: rizzdb_core::EnumTypeId,
            ) -> Option<std::sync::Arc<rizzdb_core::EnumDef>> {
                None
            }
            fn random_u64(&self) -> u64 {
                rizzdb_core::ctx::default_random_u64()
            }
            fn hash_seed(&self) -> (u64, u64) {
                (0, 0)
            }
        }
        let res = pg_regex_match(&Cancelled, &"a".repeat(10_000), "a*b", false);
        assert!(matches!(res, Err(Error::QueryCancelled { .. })));
    }

    #[test]
    fn posix_constructs_bounds_and_validation() {
        // Basic, anchors, alternation, classes, case-insensitive, bounded quantifiers.
        assert!(pg_regex_match(RC, "hello world", "^hello", false).unwrap());
        assert!(!pg_regex_match(RC, "say hello", "^hello", false).unwrap());
        assert!(pg_regex_match(RC, "say hello", "hello$", false).unwrap());
        assert!(pg_regex_match(RC, "HELLO", "^hello$", true).unwrap());
        assert!(pg_regex_match(RC, "a", "[]a]", false).unwrap());
        assert!(pg_regex_match(RC, "b", "[^]a]", false).unwrap());
        assert!(pg_regex_match(RC, "xyz", "a|", false).unwrap());
        assert!(pg_regex_match(RC, "abc123", r"^[a-z]{3}\d{2,4}$", false).unwrap());
        assert!(!pg_regex_match(RC, "abc1", r"^[a-z]{3}\d{2,4}$", false).unwrap());
        assert!(pg_regex_match(RC, "aéb", "^AÉB$", true).unwrap());
        assert!(pg_regex_match(RC, "foo", "(?:foo|bar)", false).unwrap());
        assert!(pg_regex_match(RC, "aaab", "a+?b", false).unwrap());

        // Malformed patterns and oversized state explosions return 2201B.
        for bad in [
            "[unclosed",
            "[]",
            "(unclosed",
            "a)",
            "*a",
            "a**",
            "^*",
            r"abc\",
            "[z-a]",
            "a{5,2}",
            "a{100000}",
            r"(a)\1",
        ] {
            let err = pg_regex_match(RC, "abc", bad, false).unwrap_err();
            assert!(
                matches!(err, Error::InvalidRegularExpression { .. }),
                "expected InvalidRegularExpression for {bad:?}, got {err:?}"
            );
        }
    }

    #[test]
    fn char_class_merges_ranges_searches_and_enforces_limit() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        // Unsorted, overlapping, adjacent, duplicate, surrogate gap, and char::MAX.
        let cls = CharClass::new(
            false,
            vec![
                ('d', 'f'),
                ('a', 'c'),
                ('b', 'e'),
                ('a', 'a'),
                ('\u{D7FF}', '\u{D7FF}'),
                ('\u{E000}', '\u{E000}'),
                (char::MAX, char::MAX),
                (char::MAX, char::MAX),
            ],
        );
        assert_eq!(
            cls.ranges,
            vec![
                ('a', 'f'),
                ('\u{D7FF}', '\u{D7FF}'),
                ('\u{E000}', '\u{E000}'),
                (char::MAX, char::MAX),
            ]
        );
        assert!(cls.matches('a'));
        assert!(cls.matches('d'));
        assert!(cls.matches('f'));
        assert!(!cls.matches('g'));
        assert!(cls.matches('\u{D7FF}'));
        assert!(cls.matches('\u{E000}'));
        assert!(cls.matches(char::MAX));
        assert!(cls.matches_case_insensitive('A'));
        assert!(cls.matches_case_insensitive('F'));
        assert!(!cls.matches_case_insensitive('G'));

        // Verify escaped classes (\w, \W, \s, \S, \d, \D) work with binary search after sorting.
        assert!(pg_regex_match(RC, "A", r"^\w$", false).unwrap());
        assert!(pg_regex_match(RC, "z", r"^\w$", false).unwrap());
        assert!(pg_regex_match(RC, "5", r"^\w$", false).unwrap());
        assert!(pg_regex_match(RC, "_", r"^\w$", false).unwrap());
        assert!(!pg_regex_match(RC, "-", r"^\w$", false).unwrap());
        assert!(pg_regex_match(RC, "-", r"^\W$", false).unwrap());
        assert!(!pg_regex_match(RC, "A", r"^\W$", false).unwrap());
        for ws in [' ', '\t', '\n', '\r', '\x0b', '\x0c'] {
            let s = ws.to_string();
            assert!(pg_regex_match(RC, &s, r"^\s$", false).unwrap());
            assert!(pg_regex_match(RC, &s, r"^[\s]$", false).unwrap());
            assert!(!pg_regex_match(RC, &s, r"^\S$", false).unwrap());
        }
        assert!(pg_regex_match(RC, "7", r"^\d$", false).unwrap());
        assert!(pg_regex_match(RC, "x", r"^\D$", false).unwrap());

        // MAX_CLASS_RANGES boundary: exact limit accepted, limit + 1 and [\w...] overflow rejected.
        let ok_pat = format!("[{}]", "a-a".repeat(MAX_CLASS_RANGES));
        assert!(pg_regex_match(RC, "a", &ok_pat, false).unwrap());
        assert!(compile_regex_with_opts(RC, &ok_pat, RegexOpts::default()).is_ok());

        let over_pat = format!("[{}]", "a-a".repeat(MAX_CLASS_RANGES + 1));
        assert!(matches!(
            pg_regex_match(RC, "a", &over_pat, false),
            Err(Error::InvalidRegularExpression { .. })
        ));
        assert!(matches!(
            compile_regex_with_opts(RC, &over_pat, RegexOpts::default()),
            Err(Error::InvalidRegularExpression { .. })
        ));

        let escape_over_pat = format!(r"[{}\w]", "a-a".repeat(MAX_CLASS_RANGES - 1));
        assert!(matches!(
            pg_regex_match(RC, "a", &escape_over_pat, false),
            Err(Error::InvalidRegularExpression { .. })
        ));

        // Non-ASCII case-insensitive matching charges 3x bytes before lowercasing.
        struct BudgetRes {
            budget: usize,
            used: AtomicUsize,
        }
        impl Resources for BudgetRes {
            fn check_cancel(&self) -> Result<()> {
                Ok(())
            }
            fn reserve(&self, bytes: usize) -> Result<()> {
                let prev = self.used.fetch_add(bytes, Ordering::Relaxed);
                if prev.saturating_add(bytes) > self.budget {
                    self.used.fetch_sub(bytes, Ordering::Relaxed);
                    return Err(Error::MemoryBudgetExceeded {
                        used: prev.saturating_add(bytes),
                        budget: self.budget,
                    });
                }
                Ok(())
            }
            fn release(&self, bytes: usize) {
                self.used.fetch_sub(bytes, Ordering::Relaxed);
            }
            fn metered(&self) -> bool {
                true
            }
            fn statement_micros(&self) -> i64 {
                0
            }
            fn time_zone(&self) -> &rizzdb_core::TimeZone {
                &rizzdb_core::TimeZone::UTC
            }
            fn is_read_only(&self) -> bool {
                false
            }
            fn enum_def(
                &self,
                _id: rizzdb_core::EnumTypeId,
            ) -> Option<std::sync::Arc<rizzdb_core::EnumDef>> {
                None
            }
            fn random_u64(&self) -> u64 {
                rizzdb_core::ctx::default_random_u64()
            }
            fn hash_seed(&self) -> (u64, u64) {
                (0, 0)
            }
        }
        let non_ascii = "É".repeat(64);
        let tight = BudgetRes {
            budget: non_ascii.len() * 2,
            used: AtomicUsize::new(0),
        };
        assert!(matches!(
            pg_regex_match(&tight, &non_ascii, "é", true),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        assert_eq!(tight.used.load(Ordering::Relaxed), 0);

        let roomy = BudgetRes {
            budget: non_ascii.len() * 4,
            used: AtomicUsize::new(0),
        };
        assert!(pg_regex_match(&roomy, &non_ascii, "é", true).unwrap());
        assert_eq!(roomy.used.load(Ordering::Relaxed), 0);
    }
}
