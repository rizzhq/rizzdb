#!/usr/bin/env python3
"""Run Kani formal verification harnesses with process-group cleanup and resource limits.

Spawns each crate's `cargo kani` invocation in its own POSIX process group (`start_new_session`)
and kills the entire process group on timeout, SIGINT/SIGTERM, or exit so `kani-driver`/`cbmc`
solver subprocesses can never be orphaned and leak RAM on developer or CI hosts.
"""

from __future__ import annotations

import argparse
import os
import shutil
import signal
import subprocess
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

# Ordered list matching `.github/workflows/nightly.yml` (`kani` job).
SUITES: list[tuple[str, list[str]]] = [
    ("rizzdb-wire", ["-p", "rizzdb-wire", "--target-dir", "target/kani"]),
    (
        "rizzdb-core",
        ["-p", "rizzdb-core", "--no-default-features", "--target-dir", "target/kani-core"],
    ),
    ("rizzdb-log", ["-p", "rizzdb-log", "--target-dir", "target/kani"]),
    ("rizzdb-lsm", ["-p", "rizzdb-lsm", "--target-dir", "target/kani"]),
    ("rizzdb-exec", ["-p", "rizzdb-exec", "--target-dir", "target/kani"]),
    ("rizzdb-index", ["-p", "rizzdb-index", "--target-dir", "target/kani"]),
    ("rizzdb-query", ["-p", "rizzdb-query", "--target-dir", "target/kani"]),
    (
        "rizzdb-server",
        ["-p", "rizzdb-server", "--no-default-features", "--target-dir", "target/kani-server"],
    ),
]


def kill_group(proc: subprocess.Popen[bytes] | subprocess.Popen[str]) -> None:
    """Terminate the child process group immediately so no CBMC solver survives."""
    try:
        pgid = os.getpgid(proc.pid)
        os.killpg(pgid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    try:
        proc.wait(timeout=10)
    except subprocess.TimeoutExpired:
        pass


def build_command(
    extra_args: list[str],
    mem_limit_gib: float | None,
    harnesses: list[str] | None = None,
    exact: bool = False,
) -> list[str]:
    cmd = ["cargo", "kani", *extra_args, "--output-format", "terse"]
    for harness in harnesses or []:
        cmd.extend(["--harness", harness])
    if exact:
        cmd.append("--exact")
    if mem_limit_gib is not None and mem_limit_gib > 0:
        prlimit = shutil.which("prlimit")
        if prlimit:
            limit_bytes = int(mem_limit_gib * (1024**3))
            cmd = [prlimit, f"--as={limit_bytes}", "--", *cmd]
    return cmd


def run_suite(
    name: str,
    extra_args: list[str],
    timeout_s: int,
    mem_limit_gib: float | None,
    harnesses: list[str] | None = None,
    exact: bool = False,
) -> int:
    cmd = build_command(extra_args, mem_limit_gib, harnesses=harnesses, exact=exact)
    env = os.environ.copy()
    # Kani's instrumented rustc rejects custom linker RUSTFLAGS (e.g. `-fuse-ld=mold`).
    env["CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS"] = ""
    print(f"=== kani: {name} ({' '.join(cmd)}) ===", flush=True)
    start = time.monotonic()
    proc = subprocess.Popen(
        cmd,
        cwd=ROOT,
        env=env,
        start_new_session=True,
    )

    def _handle_signal(signum: int, _frame: object) -> None:
        kill_group(proc)
        sys.exit(128 + signum)

    prev_int = signal.signal(signal.SIGINT, _handle_signal)
    prev_term = signal.signal(signal.SIGTERM, _handle_signal)
    try:
        rc = proc.wait(timeout=timeout_s)
    except subprocess.TimeoutExpired:
        print(
            f"kani: {name} TIMED OUT after {timeout_s}s; killing process group {proc.pid}",
            file=sys.stderr,
            flush=True,
        )
        kill_group(proc)
        return 124
    except BaseException:
        kill_group(proc)
        raise
    finally:
        signal.signal(signal.SIGINT, prev_int)
        signal.signal(signal.SIGTERM, prev_term)

    elapsed = time.monotonic() - start
    if rc != 0:
        print(f"kani: {name} FAILED (exit {rc}, {elapsed:.1f}s)", file=sys.stderr, flush=True)
    else:
        print(f"kani: {name} OK ({elapsed:.1f}s)", flush=True)
    return rc


# Separate target directory for `--compile-only` stub checks so normal builds stay warm.
COMPILE_ONLY_TARGET_DIR = "target/kani-check"

KANI_STUB_MACROS_SRC = """\
extern crate proc_macro;
use proc_macro::TokenStream;

#[proc_macro_attribute]
pub fn proof(_attr: TokenStream, item: TokenStream) -> TokenStream {
    let mut out: TokenStream = "#[allow(dead_code)] ".parse().unwrap();
    out.extend(item);
    out
}

#[proc_macro_attribute]
pub fn unwind(_attr: TokenStream, item: TokenStream) -> TokenStream {
    item
}
"""

KANI_STUB_LIB_SRC = """\
#![no_std]
pub use kani_stub_macros::{proof, unwind};

#[inline]
pub fn any<T>() -> T {
    loop {}
}

#[inline]
pub fn assume(_cond: bool) {}
"""


KANI_RUSTC_WRAPPER_SRC = """\
use std::env;
use std::process::{Command, ExitCode};

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() {
        return ExitCode::FAILURE;
    }
    let rustc = &args[0];
    let rest = &args[1..];
    let crate_name = rest
        .windows(2)
        .find(|w| w[0] == "--crate-name")
        .map(|w| w[1].as_str())
        .unwrap_or("");
    let is_build_script = crate_name == "build_script_build";
    let mut cmd = Command::new(rustc);
    cmd.args(rest);
    if !is_build_script && (crate_name.starts_with("rizzdb_") || crate_name == "rizzdb") {
        let lib = env::var("RIZZDB_KANI_STUB_LIB").expect("RIZZDB_KANI_STUB_LIB");
        let dir = env::var("RIZZDB_KANI_STUB_DIR").expect("RIZZDB_KANI_STUB_DIR");
        cmd.args([
            "--cfg",
            "kani",
            "--extern",
            &format!("kani={lib}"),
            "-L",
            &format!("dependency={dir}"),
            "-D",
            "warnings",
        ]);
    }
    match cmd.status() {
        Ok(s) => ExitCode::from(s.code().unwrap_or(1) as u8),
        Err(e) => {
            eprintln!("kani_rustc_wrapper: failed to exec {rustc}: {e}");
            ExitCode::FAILURE
        }
    }
}
"""


def _write_if_changed(path: Path, content: str) -> bool:
    if path.is_file() and path.read_text(encoding="utf-8") == content:
        return False
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8")
    return True


def _proc_macro_ext() -> str:
    if sys.platform == "darwin":
        return "dylib"
    if os.name == "nt":
        return "dll"
    return "so"


def _exe_ext() -> str:
    return ".exe" if os.name == "nt" else ""


def build_kani_stub(stub_dir: Path) -> tuple[Path, Path]:
    """Build minimal `#![no_std]` `kani` stub and `RUSTC_WRAPPER` into `stub_dir`."""
    stub_dir.mkdir(parents=True, exist_ok=True)
    macros_rs = stub_dir / "kani_stub_macros.rs"
    lib_rs = stub_dir / "kani.rs"
    wrapper_rs = stub_dir / "kani_rustc_wrapper.rs"
    macros_out = stub_dir / f"libkani_stub_macros.{_proc_macro_ext()}"
    lib_out = stub_dir / "libkani.rlib"
    wrapper_out = stub_dir / f"kani_rustc_wrapper{_exe_ext()}"

    macros_changed = _write_if_changed(macros_rs, KANI_STUB_MACROS_SRC)
    lib_changed = _write_if_changed(lib_rs, KANI_STUB_LIB_SRC)
    wrapper_changed = _write_if_changed(wrapper_rs, KANI_RUSTC_WRAPPER_SRC)

    if macros_changed or not macros_out.is_file():
        res = subprocess.run(
            [
                "rustc",
                "--edition=2021",
                "--crate-name",
                "kani_stub_macros",
                "--crate-type",
                "proc-macro",
                str(macros_rs),
                "-o",
                str(macros_out),
            ],
            cwd=ROOT,
            check=False,
        )
        if res.returncode != 0:
            raise RuntimeError(f"failed to compile kani stub proc-macro (exit {res.returncode})")

    if macros_changed or lib_changed or not lib_out.is_file():
        res = subprocess.run(
            [
                "rustc",
                "--edition=2021",
                "--crate-name",
                "kani",
                "--crate-type",
                "lib",
                "--extern",
                f"kani_stub_macros={macros_out}",
                str(lib_rs),
                "-o",
                str(lib_out),
            ],
            cwd=ROOT,
            check=False,
        )
        if res.returncode != 0:
            raise RuntimeError(f"failed to compile kani stub library (exit {res.returncode})")

    if wrapper_changed or not wrapper_out.is_file():
        res = subprocess.run(
            [
                "rustc",
                "--edition=2021",
                "--crate-name",
                "kani_rustc_wrapper",
                str(wrapper_rs),
                "-o",
                str(wrapper_out),
            ],
            cwd=ROOT,
            check=False,
        )
        if res.returncode != 0:
            raise RuntimeError(f"failed to compile kani rustc wrapper (exit {res.returncode})")

    return lib_out, wrapper_out


def compile_only_groups(
    selected: list[tuple[str, list[str]]],
) -> list[tuple[str, list[str], str]]:
    """Group selected Kani suites into `(label, cargo_check_cmd, target_dir)` invocations."""
    default_crates: list[str] = []
    groups: list[tuple[str, list[str], str]] = []
    for name, extra in selected:
        if "--no-default-features" in extra:
            groups.append(
                (
                    f"{name} (--no-default-features)",
                    ["cargo", "check", "-p", name, "--no-default-features", "--lib"],
                    f"{COMPILE_ONLY_TARGET_DIR}/{name}",
                )
            )
        else:
            default_crates.append(name)
    if default_crates:
        pkgs = [tok for pkg in default_crates for tok in ("-p", pkg)]
        groups.append(
            (
                ", ".join(default_crates),
                ["cargo", "check", *pkgs, "--lib"],
                f"{COMPILE_ONLY_TARGET_DIR}/default",
            )
        )
    return groups


def run_compile_only(selected: list[tuple[str, list[str]]]) -> int:
    """Type-check all `#[cfg(kani)]` modules without requiring `cargo-kani` / CBMC."""
    stub_dir = (ROOT / COMPILE_ONLY_TARGET_DIR / "stub").resolve()
    try:
        lib_kani, wrapper = build_kani_stub(stub_dir)
    except RuntimeError as exc:
        print(f"kani-check: {exc}", file=sys.stderr, flush=True)
        return 1

    for label, cmd, target_dir in compile_only_groups(selected):
        env = os.environ.copy()
        env["CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS"] = ""
        env.pop("RUSTFLAGS", None)
        env["RUSTC_WRAPPER"] = str(wrapper)
        env["RIZZDB_KANI_STUB_LIB"] = str(lib_kani)
        env["RIZZDB_KANI_STUB_DIR"] = str(stub_dir)
        env["CARGO_TARGET_DIR"] = target_dir
        print(f"=== kani-check: {label} ({' '.join(cmd)}) ===", flush=True)
        start = time.monotonic()
        res = subprocess.run(cmd, cwd=ROOT, env=env, check=False)
        elapsed = time.monotonic() - start
        if res.returncode != 0:
            print(
                f"kani-check: {label} FAILED (exit {res.returncode}, {elapsed:.1f}s)",
                file=sys.stderr,
                flush=True,
            )
            return res.returncode
        print(f"kani-check: {label} OK ({elapsed:.1f}s)", flush=True)
    print(f"kani-check: all {len(selected)} crate(s) type-checked cleanly", flush=True)
    return 0


def main(argv: list[str]) -> int:
    known = [name for name, _ in SUITES]
    parser = argparse.ArgumentParser(
        description="Run Kani harnesses with process-group cleanup and per-crate timeouts."
    )
    parser.add_argument(
        "--crates",
        help=f"comma-separated subset of crates to verify (default: {','.join(known)})",
    )
    parser.add_argument(
        "--compile-only",
        action="store_true",
        help="type-check all #[cfg(kani)] modules via a minimal stub without running CBMC",
    )
    parser.add_argument(
        "--harness",
        action="append",
        dest="harnesses",
        help="run only matching Kani harness name(s) (repeatable; requires a single crate via --crates)",
    )
    parser.add_argument(
        "--exact",
        action="store_true",
        help="pass --exact to cargo kani (requires --harness)",
    )
    parser.add_argument(
        "--timeout",
        type=int,
        default=300,
        help="per-crate wall-clock timeout in seconds before SIGKILLing the process group (default: 300)",
    )
    parser.add_argument(
        "--mem-limit-gib",
        type=float,
        default=0.0,
        help="optional RLIMIT_AS memory cap in GiB per crate (0 = disabled; recommended 8 on devboxes)",
    )
    args = parser.parse_args(argv)

    selected = SUITES
    if args.crates:
        wanted = [c.strip() for c in args.crates.split(",") if c.strip()]
        unknown = [c for c in wanted if c not in known]
        if unknown:
            parser.error(f"unknown Kani crate(s): {', '.join(unknown)} (known: {', '.join(known)})")
        selected = [(n, a) for n, a in SUITES if n in wanted]

    if args.exact and not args.harnesses:
        parser.error("--exact requires --harness")
    if args.harnesses and args.compile_only:
        parser.error("--harness cannot be combined with --compile-only")
    if args.harnesses and len(selected) != 1:
        parser.error("--harness requires selecting a single crate via --crates")

    if args.compile_only:
        return run_compile_only(selected)

    mem_cap = args.mem_limit_gib if args.mem_limit_gib > 0 else None
    for name, extra in selected:
        rc = run_suite(
            name,
            extra,
            args.timeout,
            mem_cap,
            harnesses=args.harnesses,
            exact=args.exact,
        )
        if rc != 0:
            return rc
    print(f"kani: all {len(selected)} crate(s) verified cleanly", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
