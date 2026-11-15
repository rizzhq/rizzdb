// Fixture of `scripts/check-disallowed.sh` (Phase 21 exit 2): `TableProbe` uses in engine
// code. The script expects exactly the lines that end with a VIOLATION comment to be
// reported. This file is never compiled.

fn engine(t: &Table) -> usize {
    let a = t.probe.version_count(); // VIOLATION: no marker
    let b = t.lsm.probe().status(); // VIOLATION: no marker
    // probe: the marker on the line before allows the call
    let c = t.probe.key_count();
    let d = t.probe.key_count(); // probe: a marker on the same line allows it
    let e = t
        .probe // VIOLATION: a chain split by rustfmt
        .key_count();
    let p = &t.probe; // VIOLATION: a borrow
    let q = Arc::clone(&t.probe); // VIOLATION: a clone
    let r = TableProbe::key_count(&*t.probe); // VIOLATION: a path call
    let Table { probe, .. } = t; // VIOLATION: a destructuring pattern
    let probes = t.probes.len(); // another field: not a use
    a + b + c + d + e + probes
}

#[cfg(test)]
mod tests {
    fn test_code_is_exempt(t: &Table) -> usize {
        if t.id.get() > 0 {
            return t.probe.version_count();
        }
        t.probe.key_count()
    }
}

#[cfg(all(test, not(loom)))]
impl Table {
    fn a_test_impl_is_exempt(&self) -> usize {
        self.probe.key_count()
    }
}

fn engine_after_test_items(t: &Table) -> usize {
    t.probe.version_count() // VIOLATION: engine code after a test module
}
