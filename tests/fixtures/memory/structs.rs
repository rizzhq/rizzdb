// Fixture for `untracked_struct_collections`: raw std collections in data-path structs.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

struct BadState {
    rows: Vec<u64>, // VIOLATION: untracked Vec
    by_key: HashMap<u64, String>, // VIOLATION: untracked HashMap
    ordered: BTreeMap<u64, u64>, // VIOLATION: untracked BTreeMap
    queue: VecDeque<u8>, // VIOLATION: untracked VecDeque
    seen: HashSet<u64>, // VIOLATION: untracked HashSet
    keys: BTreeSet<u64>, // VIOLATION: untracked BTreeSet
    wrapped: Option<Vec<u8>>, // VIOLATION: nested untracked Vec
}

struct GoodTracked {
    rows: TrackedVec<u64>,
    buf: TrackedBuf,
    acct_v: AccountingVec<u64>,
    acct_b: AccountingBuf,
    alloc_vec: Vec<u8, AccountingAlloc>,
    // mem-bounded: O(schema) projected columns
    cols: Vec<usize>,
    tags: HashSet<String>, // mem-bounded: O(schema) index names
}

/// Small schema-bounded plan metadata.
// mem-bounded: O(schema) compiled plan metadata
struct GoodWholeStruct {
    cols: Vec<usize>,
    names: HashMap<String, usize>,
}

/// Borrowed scratch buffers own no heap allocation and are allowed without `// mem-bounded:`.
struct GoodBorrowed<'a> {
    rows: &'a Vec<u64>,
    scratch: &'a mut HashMap<u64, String>,
}

#[cfg(test)]
mod tests {
    struct TestOnly {
        items: Vec<u64>,
        map: HashMap<u64, u64>,
    }
}
