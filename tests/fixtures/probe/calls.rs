// Fixture of `scripts/check-disallowed.sh` (Phase 21 exit 2): `TableProbe` calls in engine
// code. The script expects exactly the two lines marked VIOLATION below to be reported. This
// file is never compiled.

fn engine(t: &Table) -> usize {
    let a = t.probe.version_count(); // VIOLATION: no marker
    let b = t.lsm.probe().status(); // VIOLATION: no marker
    // probe: the marker on the line before allows the call
    let c = t.probe.key_count();
    let d = t.probe.key_count(); // probe: a marker on the same line allows it
    a + b + c + d
}

#[cfg(test)]
mod tests {
    fn test_code_is_exempt(t: &Table) -> usize {
        t.probe.version_count()
    }
}
