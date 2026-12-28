//! `cargo xtask`: the repository's checks that read Rust sources.
//!
//! - `cargo xtask check-disallowed`: the source lints ([`lint`]).
//! - `cargo xtask count-lines`: the production, support and test line counts ([`count`]).
//! - `cargo xtask health`: deterministic subsystem health, DRY clones, and oracle coverage ([`health`]).
//!
//! Not part of the engine: this tool reads the working tree with `std::fs` and runs `cargo`
//! and `git`, which ADR-0011 keeps out of engine code.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

mod count;
mod health;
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
        ["health"] => (
            "health",
            health::run(&root, health::HealthMode::Markdown { since: None })
                .map(|out| print!("{out}")),
        ),
        ["health", "--since", rev] => (
            "health",
            health::run(
                &root,
                health::HealthMode::Markdown {
                    since: Some((*rev).to_owned()),
                },
            )
            .map(|out| print!("{out}")),
        ),
        ["health", "--json"] => (
            "health",
            health::run(&root, health::HealthMode::Json { since: None }).map(|out| print!("{out}")),
        ),
        ["health", "--json", "--since", rev] | ["health", "--since", rev, "--json"] => (
            "health",
            health::run(
                &root,
                health::HealthMode::Json {
                    since: Some((*rev).to_owned()),
                },
            )
            .map(|out| print!("{out}")),
        ),
        ["health", "--check"] => (
            "health",
            health::run(&root, health::HealthMode::Check).map(|out| print!("{out}")),
        ),
        ["health", "--check-coverage"] => (
            "health",
            health::run(&root, health::HealthMode::CheckCoverage).map(|out| print!("{out}")),
        ),
        ["health", "--update-baseline"] => (
            "health",
            health::run(&root, health::HealthMode::UpdateBaseline).map(|out| print!("{out}")),
        ),
        ["health", "--subsystem", slug] => (
            "health",
            health::run(&root, health::HealthMode::Subsystem((*slug).to_owned()))
                .map(|out| print!("{out}")),
        ),
        _ => {
            eprintln!(
                "usage: cargo xtask check-disallowed | count-lines | health [--json | --since <git-ref> | --check | --check-coverage | --update-baseline | --subsystem <slug>]"
            );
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
