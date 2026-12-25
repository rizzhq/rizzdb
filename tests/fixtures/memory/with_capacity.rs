// Fixture for `unbounded_with_capacity`: every marked line must be flagged and no others.

const FIXED_CAP: usize = 64;

fn bad_calls(off: usize, count: u32, rows: &[u8], width: usize) {
    let _: VecDeque<u8> = VecDeque::with_capacity(off + 1); // VIOLATION: non-constant VecDeque capacity
    let _: Vec<u8> = Vec::with_capacity(count as usize); // VIOLATION: untrusted cast capacity
    let _: HashMap<u64, u64> = HashMap::with_capacity(off); // VIOLATION: non-constant HashMap capacity
    let _: Vec<u8> = Vec::with_capacity(rows.len() * width); // VIOLATION: variable multiplicative capacity
    let _: Vec<u8> = Vec::with_capacity(rows.len() * 64); // VIOLATION: large multiplicative capacity
}

fn ok_calls(off: usize, count: usize, rows: &[u8]) {
    let _: Vec<u8> = Vec::with_capacity(16);
    let _: VecDeque<u8> = VecDeque::with_capacity(FIXED_CAP + 1);
    let _: Vec<u8> = Vec::with_capacity(rows.len());
    let _: Vec<u8> = Vec::with_capacity(1 + rows.len() * 8);
    let _: Vec<u8> = Vec::with_capacity(count.min(1024));
    let _: Vec<u8> = Vec::with_capacity(1024.min(off));
    let clamped = count.clamp(16, 256);
    let _: Vec<u8> = Vec::with_capacity(clamped);
    // mem-bounded: pre-validated against QueryMemoryPool
    let _: Vec<u8> = Vec::with_capacity(off);
}

#[cfg(test)]
mod tests {
    fn test_allowed(n: usize) {
        let _: VecDeque<u8> = VecDeque::with_capacity(n + 1);
        let _: Vec<u8> = Vec::with_capacity(n);
    }
}
