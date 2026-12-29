//! Fixture for the `error-string-matching` rule (`ADR-0125`).
//!
//! Marked lines must be flagged; all other lines must be accepted.

enum Error {
    InvalidQuery { message: String },
    Unsupported { message: String },
    QueryCancelled { reason: String },
    Io { op: &'static str, message: String },
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidQuery { message }
            | Self::Unsupported { message }
            | Self::Io { message, .. } => f.write_str(message),
            Self::QueryCancelled { reason } => f.write_str(reason),
        }
    }
}

fn bad_match_arm(err: &Error) -> &'static str {
    match err {
        Error::InvalidQuery { message } => {
            if message.contains("ambiguous") { // VIOLATION:
                "42702"
            } else if message.starts_with("schema ") { // VIOLATION:
                "3F000"
            } else if message == "no schema" { // VIOLATION:
                "3F000"
            } else {
                "42601"
            }
        }
        Error::Unsupported { message } if message.ends_with("is not an LSM table") => "0A000", // VIOLATION:
        Error::QueryCancelled { reason } if reason.contains("timeout") => "57014", // VIOLATION:
        _ => "XX000",
    }
}

fn bad_if_let_and_to_string(err: &Error) -> bool {
    if let Error::Io { message, .. } = err {
        if message.strip_prefix('[').is_some() { // VIOLATION:
            return true;
        }
    }
    let msg = err.to_string();
    if msg.contains("current transaction is aborted") { // VIOLATION:
        return true;
    }
    err.to_string().contains("transaction block") // VIOLATION:
}

fn allowed_patterns(err: &Error, col_name: &str) -> bool {
    // Checking static `op` tag on `Error::Io` is allowed (not prose `message`/`reason`).
    if let Error::Io { op, .. } = err {
        if *op == "pgwire_write" || op.starts_with("copy_out_") {
            return true;
        }
    }
    // Logging or formatting `message` is allowed.
    if let Error::InvalidQuery { message } = err {
        let _formatted = format!("error: {message}");
    }
    // Normal non-error string checks are allowed.
    col_name.starts_with("pg_") && col_name.contains('.')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_assertions_are_allowed(err: &Error) {
        if let Error::InvalidQuery { message } = err {
            assert!(message.contains("expected text"));
        }
        assert!(err.to_string().contains("anything"));
    }
}
