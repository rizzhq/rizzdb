//! The kernels both models call: selection, hash aggregation and hash join over [`Chunk`]s.

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::Arc;

use rizzdb_core::{Column, ColumnVec, DataType};

use crate::Chunk;

/// A multiply-rotate hasher for integer keys and short strings.
#[derive(Default)]
pub struct FxHasher(u64);

const SEED: u64 = 0x51_7c_c1_b7_27_22_0a_95;

impl Hasher for FxHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(8) {
            let mut buf = [0u8; 8];
            buf[..chunk.len()].copy_from_slice(chunk);
            self.write_u64(u64::from_le_bytes(buf));
        }
    }
    fn write_u64(&mut self, x: u64) {
        self.0 = (self.0.rotate_left(5) ^ x).wrapping_mul(SEED);
    }
    fn write_i64(&mut self, x: i64) {
        self.write_u64(x.cast_unsigned());
    }
    fn write_u32(&mut self, x: u32) {
        self.write_u64(u64::from(x));
    }
    fn write_usize(&mut self, x: usize) {
        self.write_u64(x as u64);
    }
}

type Fx = BuildHasherDefault<FxHasher>;

fn ints(col: &Column) -> &[i64] {
    match col.data() {
        ColumnVec::Int64(v) => v,
        other => panic!("expected an integer column, got {other:?}"),
    }
}

/// A predicate over a chunk's columns.
#[derive(Clone, Debug)]
pub enum Pred {
    /// `col <= v`.
    LeI64(usize, i64),
    /// `col >= v`.
    GeI64(usize, i64),
    /// `col = v`.
    EqBool(usize, bool),
    /// `col = v`.
    EqText(usize, Arc<str>),
    /// Both.
    And(Box<Pred>, Box<Pred>),
}

impl Pred {
    /// The rows of `chunk` the predicate holds for, ascending (NULL is not a match).
    pub fn select(&self, chunk: &Chunk) -> Vec<usize> {
        let mut sel = Vec::with_capacity(chunk.len);
        match self {
            Pred::LeI64(c, v) => {
                let col = &chunk.cols[*c];
                let (data, valid) = (ints(col), col.validity());
                sel.extend((0..chunk.len).filter(|&i| data[i] <= *v && valid[i]));
            }
            Pred::GeI64(c, v) => {
                let col = &chunk.cols[*c];
                let (data, valid) = (ints(col), col.validity());
                sel.extend((0..chunk.len).filter(|&i| data[i] >= *v && valid[i]));
            }
            Pred::EqBool(c, v) => {
                let col = &chunk.cols[*c];
                let ColumnVec::Bool(data) = col.data() else {
                    panic!("expected a boolean column");
                };
                let valid = col.validity();
                sel.extend((0..chunk.len).filter(|&i| data[i] == *v && valid[i]));
            }
            Pred::EqText(c, v) => {
                let col = &chunk.cols[*c];
                let valid = col.validity();
                match col.data() {
                    ColumnVec::Text(data) => {
                        sel.extend((0..chunk.len).filter(|&i| valid[i] && *data[i] == **v));
                    }
                    ColumnVec::Dict(d) => {
                        let hit: Vec<bool> = (0..d.code_count())
                            .map(|code| **d.string(code as u32) == **v)
                            .collect();
                        sel.extend(
                            (0..chunk.len).filter(|&i| valid[i] && hit[d.codes[i] as usize]),
                        );
                    }
                    other => panic!("expected a text column, got {other:?}"),
                }
            }
            Pred::And(a, b) => {
                let first = a.select(chunk);
                let narrowed = gather(chunk, &first, &(0..chunk.cols.len()).collect::<Vec<_>>());
                sel.extend(b.select(&narrowed).into_iter().map(|i| first[i]));
            }
        }
        sel
    }
}

/// Columns `keep` of `chunk` at rows `sel`. All rows selected: the columns are shared.
pub fn gather(chunk: &Chunk, sel: &[usize], keep: &[usize]) -> Chunk {
    let cols = if sel.len() == chunk.len {
        keep.iter().map(|&c| chunk.cols[c].clone()).collect()
    } else {
        keep.iter()
            .map(|&c| Arc::new(chunk.cols[c].gather(sel)))
            .collect()
    };
    Chunk {
        cols,
        len: sel.len(),
    }
}

/// An aggregate over one column of a chunk.
#[derive(Clone, Copy, Debug)]
pub enum Agg {
    /// `COUNT(*)`.
    Count,
    /// `SUM(col)` of an integer column.
    Sum(usize),
}

/// The grouping columns (none, one integer, or one text column) and the aggregates.
#[derive(Clone, Debug)]
pub struct AggSpec {
    /// The grouping column and whether it is text.
    pub key: Option<(usize, bool)>,
    /// The aggregates, in output order after the key.
    pub aggs: Vec<Agg>,
}

/// A group's key.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum GroupKey {
    /// No grouping column.
    Unit,
    /// An integer key.
    Int(i64),
    /// A text key.
    Text(Arc<str>),
}

/// A hash aggregate's state: one accumulator row per group.
pub struct AggState {
    spec: AggSpec,
    by_int: HashMap<i64, u32, Fx>,
    by_text: HashMap<Arc<str>, u32, Fx>,
    keys: Vec<GroupKey>,
    /// `aggs.len()` accumulators per group.
    accs: Vec<i128>,
}

impl AggState {
    /// An empty state.
    pub fn new(spec: AggSpec) -> Self {
        Self {
            spec,
            by_int: HashMap::default(),
            by_text: HashMap::default(),
            keys: Vec::new(),
            accs: Vec::new(),
        }
    }

    fn group(&mut self, key: GroupKey) -> u32 {
        let next = self.keys.len() as u32;
        let gid = match &key {
            GroupKey::Unit => 0,
            GroupKey::Int(k) => *self.by_int.entry(*k).or_insert(next),
            GroupKey::Text(s) => match self.by_text.get(s) {
                Some(g) => *g,
                None => {
                    self.by_text.insert(s.clone(), next);
                    next
                }
            },
        };
        if gid == next {
            self.keys.push(key);
            self.accs.resize(self.accs.len() + self.spec.aggs.len(), 0);
        }
        gid
    }

    /// The group of each row of `chunk`.
    fn group_ids(&mut self, chunk: &Chunk) -> Vec<u32> {
        match self.spec.key {
            None => {
                let g = self.group(GroupKey::Unit);
                vec![g; chunk.len]
            }
            Some((c, false)) => {
                let data = ints(&chunk.cols[c]);
                let next = self.keys.len();
                let mut out = Vec::with_capacity(chunk.len);
                for &k in &data[..chunk.len] {
                    let fresh = (self.keys.len()) as u32;
                    let gid = *self.by_int.entry(k).or_insert(fresh);
                    if gid == fresh {
                        self.keys.push(GroupKey::Int(k));
                    }
                    out.push(gid);
                }
                let added = self.keys.len() - next;
                self.accs
                    .resize(self.accs.len() + added * self.spec.aggs.len(), 0);
                out
            }
            Some((c, true)) => match chunk.cols[c].data() {
                ColumnVec::Dict(d) => {
                    // One lookup per distinct code of the chunk, not per row.
                    let mut of_code = vec![u32::MAX; d.code_count()];
                    let mut out = Vec::with_capacity(chunk.len);
                    for &code in &d.codes[..chunk.len] {
                        let slot = of_code[code as usize];
                        let gid = if slot == u32::MAX {
                            let g = self.group(GroupKey::Text(d.string(code).clone()));
                            of_code[code as usize] = g;
                            g
                        } else {
                            slot
                        };
                        out.push(gid);
                    }
                    out
                }
                ColumnVec::Text(data) => data[..chunk.len]
                    .iter()
                    .map(|s| self.group(GroupKey::Text(s.clone())))
                    .collect(),
                other => panic!("expected a text column, got {other:?}"),
            },
        }
    }

    /// Adds the rows of `chunk`.
    pub fn update(&mut self, chunk: &Chunk) {
        if chunk.len == 0 {
            return;
        }
        let gids = self.group_ids(chunk);
        let n = self.spec.aggs.len();
        for (a, agg) in self.spec.aggs.clone().into_iter().enumerate() {
            match agg {
                Agg::Count => {
                    for &g in &gids {
                        self.accs[g as usize * n + a] += 1;
                    }
                }
                Agg::Sum(c) => {
                    let col = &chunk.cols[c];
                    let (data, valid) = (ints(col), col.validity());
                    for (i, &g) in gids.iter().enumerate() {
                        if valid[i] {
                            self.accs[g as usize * n + a] += i128::from(data[i]);
                        }
                    }
                }
            }
        }
    }

    /// Adds another state's groups (the combine step of a parallel pipeline).
    pub fn merge(&mut self, other: AggState) {
        let n = self.spec.aggs.len();
        for (g, key) in other.keys.into_iter().enumerate() {
            let mine = self.group(key) as usize;
            for a in 0..n {
                self.accs[mine * n + a] += other.accs[g * n + a];
            }
        }
    }

    /// The groups in key order: the key, then each aggregate.
    pub fn finish(self) -> Vec<(GroupKey, Vec<i128>)> {
        let n = self.spec.aggs.len();
        let mut rows: Vec<(GroupKey, Vec<i128>)> = self
            .keys
            .into_iter()
            .enumerate()
            .map(|(g, k)| (k, self.accs[g * n..(g + 1) * n].to_vec()))
            .collect();
        if rows.is_empty() && self.spec.key.is_none() {
            rows.push((GroupKey::Unit, vec![0; n]));
        }
        rows.sort();
        rows
    }
}

/// A hash join's build side: an integer key to the row of the payload columns.
#[derive(Default)]
pub struct JoinTable {
    map: HashMap<i64, u32, Fx>,
    payload: Vec<Column>,
    rows: usize,
}

impl JoinTable {
    /// Adds the rows of `chunk`: key column `key`, payload columns `payload`.
    pub fn add(&mut self, chunk: &Chunk, key: usize, payload: &[usize]) {
        if self.payload.is_empty() {
            self.payload = payload
                .iter()
                .map(|&c| Column::empty(chunk.cols[c].data_type()))
                .collect();
        }
        let keys = ints(&chunk.cols[key]);
        for (i, &k) in keys[..chunk.len].iter().enumerate() {
            self.map.insert(k, (self.rows + i) as u32);
        }
        for (out, &c) in self.payload.iter_mut().zip(payload) {
            // The payload is plain text: a dictionary column appends its strings.
            let src = &chunk.cols[c];
            if matches!(src.data_type(), DataType::Text) {
                for i in 0..chunk.len {
                    out.push_from(src, i);
                }
            } else {
                out.append(src, 0..chunk.len);
            }
        }
        self.rows += chunk.len;
    }

    /// Turns text payload columns into dictionary columns, so a probe copies codes instead of
    /// taking a reference to a string that every thread shares.
    pub fn seal(&mut self) {
        for col in &mut self.payload {
            if let Some(dict) = col.to_dict() {
                *col = dict;
            }
        }
    }

    /// The matching rows of `chunk` (key column `key`): its columns `keep`, then the payload.
    pub fn probe(&self, chunk: &Chunk, key: usize, keep: &[usize]) -> Chunk {
        let keys = ints(&chunk.cols[key]);
        let valid = chunk.cols[key].validity();
        let mut left = Vec::with_capacity(chunk.len);
        let mut right = Vec::with_capacity(chunk.len);
        for (i, k) in keys[..chunk.len].iter().enumerate() {
            if valid[i]
                && let Some(&r) = self.map.get(k)
            {
                left.push(i);
                right.push(r as usize);
            }
        }
        let mut out = gather(chunk, &left, keep);
        out.cols
            .extend(self.payload.iter().map(|p| Arc::new(p.gather(&right))));
        out
    }
}
