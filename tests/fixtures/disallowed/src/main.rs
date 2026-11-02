//! Must fail clippy with `disallowed_methods` once for each method in clippy.toml (ADR 0011).

use std::fs::{self, File, OpenOptions};
use std::thread;

fn main() {
    let _ = File::open("x");
    let _ = File::create("x");
    let _ = OpenOptions::new().open("x");
    let _ = fs::read("x");
    let _ = fs::read_to_string("x");
    let _ = fs::write("x", b"");
    let _ = fs::rename("x", "y");
    let _ = fs::remove_file("x");
    let _ = fs::remove_dir_all("x");
    let _ = fs::create_dir("x");
    let _ = fs::create_dir_all("x");
    let _ = fs::read_dir("x");
    let _ = fs::metadata("x");
    let _ = fs::copy("x", "y");
    let _: u64 = rand::random();
    let _ = rand::rng();
    let _ = thread::spawn(|| ()).join();
    let _ = thread::Builder::new().spawn(|| ());
    thread::scope(|_| ());
}
