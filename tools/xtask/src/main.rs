//! `cargo xtask`: the repository's checks that read Rust sources.
//!
//! - `cargo xtask check-disallowed`: the source lints ([`lint`]).
//! - `cargo xtask count-lines`: the production, support and test line counts ([`count`]).
//!
//! Not part of the engine: this tool reads the working tree with `std::fs` and runs `cargo`
//! and `git`, which ADR-0011 keeps out of engine code.
#![allow(clippy::disallowed_methods)]

mod count;
mod lint;
mod refs;
mod tokens;

use std::path::PathBuf;
use std::process::ExitCode;

fn main() -> ExitCode {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let root = root.canonicalize().unwrap_or(root);
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (name, result) = match args.as_slice() {
        ["check-disallowed"] => ("check-disallowed", lint::check_disallowed(&root)),
        ["count-lines"] => (
            "count-lines",
            count::count_lines(&root).map(|table| print!("{table}")),
        ),
        _ => {
            eprintln!("usage: cargo xtask check-disallowed | count-lines");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{name}: {message}");
            ExitCode::FAILURE
        }
    }
}
