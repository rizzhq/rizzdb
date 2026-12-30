// Fixture for `error_classifier_wildcards`: Error classifiers must match exhaustively.

enum Error {
    Io,
    Closed,
    Other,
}

fn sqlstate(err: &Error) -> &'static str {
    match err {
        Error::Io => "58030",
        _ => "XX000", // VIOLATION: wildcard arm in sqlstate
    }
}

fn classify_verify_err(err: Error) -> u8 {
    match err {
        e @ Error::Closed => {
            let _ = e;
            1
        }
        other => { // VIOLATION: catch-all ident arm in classify_*_err
            let _ = other;
            2
        }
    }
}

fn classify_load_error(err: &Error) -> u8 {
    match err {
        Error::Io | _ => 1, // VIOLATION: wildcard inside or-pattern
    }
}

impl Error {
    fn recovery_class(&self) -> u8 {
        match self {
            Self::Io => 1,
            _ => 2, // VIOLATION: wildcard arm in Error::recovery_class
        }
    }
}

fn sqlstate_ok(err: &Error) -> &'static str {
    match err {
        Error::Io => "58030",
        Error::Closed => "57P01",
        Error::Other => "XX000",
    }
}

fn classify_verify_err_ok(err: Error) -> u8 {
    // Non-Error helper match inside a classifier may still use `_`.
    let tag = match 1u8 {
        0 => 0,
        _ => 1,
    };
    let _ = tag;
    match err {
        e @ Error::Closed => {
            let _ = e;
            1
        }
        e @ (Error::Io | Error::Other) => {
            let _ = e;
            2
        }
    }
}

fn unrelated_helper(err: &Error) -> bool {
    match err {
        Error::Closed => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sqlstate(err: &Error) -> &'static str {
        match err {
            Error::Io => "58030",
            _ => "XX000",
        }
    }
}
