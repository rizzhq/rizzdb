// Fixture for `unbounded_dynamic_allocations`: every marked line must be flagged and no others.

const FIXED_CAP: usize = 64;

fn bad_calls(off: usize, count: u32, rows: &[u8], width: usize, buf: &mut Vec<u8>) {
    let _: VecDeque<u8> = VecDeque::with_capacity(off + 1); // VIOLATION: non-constant VecDeque capacity
    let _: Vec<u8> = Vec::with_capacity(count as usize); // VIOLATION: untrusted cast capacity
    let _: HashMap<u64, u64> = HashMap::with_capacity(off); // VIOLATION: non-constant HashMap capacity
    let _: FxMap<u64, u64> = FxMap::with_capacity(off); // VIOLATION: non-constant FxMap capacity
    let _: String = String::with_capacity(off); // VIOLATION: non-constant String capacity
    let _: Vec<u8> = Vec::with_capacity(rows.len() * width); // VIOLATION: variable multiplicative capacity
    let _: Vec<u8> = Vec::with_capacity(rows.len() * 64); // VIOLATION: large multiplicative capacity
    let _ = vec![0u8; off]; // VIOLATION: repeat-form vec! with dynamic count
    let _ = vec![0u8; count as usize]; // VIOLATION: repeat-form vec! with untrusted cast
    buf.resize(off, 0); // VIOLATION: unclamped Vec::resize
    buf.resize_with(off, Default::default); // VIOLATION: unclamped Vec::resize_with
    buf.reserve(off); // VIOLATION: unclamped Vec::reserve
    buf.reserve_exact(off); // VIOLATION: unclamped Vec::reserve_exact
}

fn ok_calls(
    off: usize,
    count: usize,
    rows: &[u8],
    buf: &mut Vec<u8>,
    pool: &Pool,
    res: &mut Reservation,
) -> Result<(), ()> {
    let _: Vec<u8> = Vec::with_capacity(16);
    let _: VecDeque<u8> = VecDeque::with_capacity(FIXED_CAP + 1);
    let _: String = String::with_capacity(64);
    let _: Vec<u8> = Vec::with_capacity(rows.len());
    let _: Vec<u8> = Vec::with_capacity(1 + rows.len() * 8);
    let _: Vec<u8> = Vec::with_capacity(count.min(1024));
    let _: Vec<u8> = Vec::with_capacity(1024.min(off));
    let clamped = count.clamp(16, 256);
    let _: Vec<u8> = Vec::with_capacity(clamped);
    // List literals `vec![a, b]` must NOT trigger repeat-form detection.
    let _ = vec![off, count];
    let _ = vec![0u8; FIXED_CAP];
    let _ = vec![0u8; rows.len()];
    let _ = vec![0u8; count.min(256)];
    buf.resize(FIXED_CAP, 0);
    buf.resize(rows.len(), 0);
    buf.resize_with(count.min(64), Default::default);
    buf.reserve(rows.len());
    buf.reserve_exact(count.min(128));
    // Budget / reservation APIs must NOT trigger collection rules.
    let _ = pool.reserve(off)?;
    res.resize(off)?;
    match res.reserve(off) {
        Ok(_) => {}
        Err(_) => {}
    }
    // alloc-bounded: pre-validated against QueryMemoryPool
    let _: Vec<u8> = Vec::with_capacity(off);
    // alloc-bounded: pre-validated against QueryMemoryPool
    let _ = vec![0u8; off];
    // alloc-bounded: pre-validated against QueryMemoryPool
    buf.resize(off, 0);
    // alloc-bounded: pre-validated against QueryMemoryPool
    buf.reserve(off);
    Ok(())
}

#[cfg(test)]
mod tests {
    fn test_allowed(n: usize, buf: &mut Vec<u8>) {
        let _: VecDeque<u8> = VecDeque::with_capacity(n + 1);
        let _: Vec<u8> = Vec::with_capacity(n);
        let _ = vec![0u8; n];
        buf.resize(n, 0);
        buf.reserve(n);
    }
}
