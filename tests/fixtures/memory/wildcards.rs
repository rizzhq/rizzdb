// Fixture for `byte_estimator_wildcards`: `_ =>` in integer-returning `*_bytes` / `approx_bytes`.

enum Kind {
    A,
    B,
}

fn value_bytes(k: &Kind) -> usize {
    match k {
        Kind::A => 8,
        _ => 0, // VIOLATION: wildcard in *_bytes estimator
    }
}

struct Holder(Kind);

impl Holder {
    fn approx_bytes(&self) -> u64 {
        match self.0 {
            Kind::A => 16,
            _ => 0, // VIOLATION: wildcard in approx_bytes estimator
        }
    }

    fn exact_bytes(&self) -> usize {
        match self.0 {
            Kind::A => 16,
            Kind::B => 24,
        }
    }

    fn catchall_ident_bytes(&self) -> usize {
        match self.0 {
            Kind::A => 16,
            other => 0, // VIOLATION: catch-all ident wildcard in *_bytes estimator
        }
    }

    fn option_bytes(v: Option<usize>) -> usize {
        match v {
            Some(n) => n,
            None => 0,
        }
    }

    // Not a byte estimator (returns Option, not an integer byte count).
    fn from_bytes(b: &[u8]) -> Option<u8> {
        match b.first() {
            Some(&x) => Some(x),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    fn test_bytes(x: u8) -> usize {
        match x {
            0 => 1,
            _ => 2,
        }
    }
}
